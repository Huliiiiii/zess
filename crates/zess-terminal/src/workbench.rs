use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use zess_filter::QueryKind;
use zess_git::DiffSide;
use zess_plugin::review::ReviewCommand;
use zess_plugin::{
    BindingCatalog, CommandCount, ConfirmationAction, HostRequest, KeyScopeId, ModeId, Navigation,
    OUTLINE, PaneCommand, PreviewArea, RestartTarget,
};
#[cfg(test)]
use zess_protocol::resource::PageFilter;
use zess_protocol::{
    BufferKind, ClientActionKind, CommandAction, CommandOutcome, CommandTarget,
    LanguageCapabilities, SessionSnapshot, ViewSelection, ViewSnapshot,
    bindings::BindingCommand,
    document::DocumentEvent,
    resource::{
        FilterKind, PageCacheEntry, PageDocument, PageId, ResourceCacheInvalidation,
        ResourceUpdate, ResourceUpdateKind,
    },
    workspace_view::{
        Axis, Direction, DocumentLayer, DocumentPane, DocumentPanes, DocumentViewState, PanePages,
        WorkspaceView,
    },
};
use zess_text::{
    ClipboardRead, DiagnosticDirection, SourceCopyCommand, TextCommand, TextEffect, TextPromptKind,
};
use zess_ui::{MouseEvent, MouseKind};

use crate::{
    documents::{CloseTarget, DocumentUpdate, Documents, LanguageSource},
    editor::{
        ClientEditor, ClientInput, KeyContext, PrefixTarget, PromptEvent, filter::FilterTarget,
    },
    pages::{
        GitWorktreeChange, GitWorktreeChanges, PageMouseHit, Pages, StageWorktreePublication,
        live_diff::{BASELINE_VIEW, SnapshotSelection},
    },
};

mod code_actions;
mod events;
mod git;

mod excerpt_motion;
mod git_gutter;
pub(super) mod host;
mod layer;
use layer::Draft;
mod excerpts;
mod panes;
mod presentation;
mod quote;
mod result_loading;
mod review;
mod script;
pub(super) use script::PendingScript;
mod stack;
use stack::{CursorNavigation, EditorLayer};
mod surface;
mod workspace_search;
use presentation::DocumentHits;
pub(crate) use presentation::text_view_options;
use surface::{DocumentEditor, PaneSurface, WriteOrQuit};

#[cfg(test)]
mod tests;

#[derive(PartialEq, Eq)]
pub(super) struct CodeActionQuery {
    pub(super) source: LanguageSource,
    pub(super) range: zess_protocol::TextRange,
}

pub(crate) enum JumpRestore {
    Restored,
    Unavailable,
    Waiting,
}

pub(super) enum Effect {
    Command(CommandAction),
    IndexWriteFailed,
    CodeActions(CodeActionQuery),
    CopySymbolName {
        position: zess_protocol::SymbolPosition,
        word: String,
    },
    FormatDocument(LanguageSource),
    PendingScript(PendingScript),
    ReloadDocument {
        buffer_id: u64,
    },
    OpenDocument {
        view_id: u64,
        path: Option<String>,
    },
    DocumentJump {
        source: JumpSource,
        action: CommandAction,
    },
    ClipboardRead {
        id: u64,
        primary: bool,
    },
    ClipboardWrite {
        primary: bool,
        text: String,
    },
    Notice(String),
    Error(zess_error::ErrorReport),
    CopySessionId,
    OpenSessionManager,
    Restart(RestartTarget),
}

pub(super) enum FileEdit {
    Command(TextCommand),
    Count(u8),
    Paste(String),
}

#[derive(Clone, Copy)]
enum TextTarget {
    Document(DocumentPane),
    GitBaseline(DocumentPane),
    Preview(u64),
    Draft,
}

impl From<DocumentPane> for TextTarget {
    fn from(pane: DocumentPane) -> Self {
        Self::Document(pane)
    }
}

struct SubmittedPrompt {
    subscription_id: u64,
    purpose: String,
    owner: PromptOwner,
}

enum PromptOwner {
    Minibuffer,
    Draft(u64),
}

enum PromptTarget {
    CodeActions {
        query: CodeActionQuery,
        version: u64,
        menu: zess_protocol::CodeActionMenuId,
    },
    Text(TextTarget, TextPromptKind, CursorNavigation),
    ExcerptSearch(TextPromptKind, CursorNavigation),
    Filter {
        page: (PageId, Option<u64>),
        git_origin: Option<git::GitFilterSelection>,
    },
    WorkspaceSearch,
    SearchFilter(Box<workspace_search::FilterEdit>),
    Page {
        purpose: String,
        navigation: CursorNavigation,
        confirmation: Option<(u64, String)>,
    },
}

pub(super) struct JumpSource {
    pane: DocumentPane,
    generation: u64,
    navigation: CursorNavigation,
}

#[derive(Clone, Copy)]
enum JumpDestination {
    Position(Option<usize>),
    Lines { start_line: usize, end_line: usize },
}

struct DocumentJump {
    source: JumpSource,
    buffer_id: u64,
    destination: JumpDestination,
    version: u64,
}

struct DeferredView {
    state: DocumentViewState,
    selection: Option<SnapshotSelection>,
}

impl DeferredView {
    fn for_replacement(documents: &Documents, pane: DocumentPane) -> Option<Self> {
        let DocumentPane { buffer_id, view_id } = pane;
        let state = documents.view_state(buffer_id, view_id)?;
        let selection = SnapshotSelection::capture(documents.text(buffer_id)?, view_id);
        Some(Self {
            state,
            selection: Some(selection),
        })
    }

    fn restore(self, documents: &mut Documents, buffer: u64, view: u64) -> Result<()> {
        documents.restore_deferred_view(buffer, view, self.state)?;
        if let Some(selection) = self.selection {
            let text = documents
                .text_mut(buffer)
                .expect("the restored view belongs to a loaded document");
            selection.restore(text, view);
        }
        Ok(())
    }
}

impl From<DocumentViewState> for DeferredView {
    fn from(state: DocumentViewState) -> Self {
        Self {
            state,
            selection: None,
        }
    }
}

#[derive(Default)]
pub(super) struct Workbench {
    pub(super) editor: ClientEditor,
    pub(super) documents: Documents,
    pub(super) pages: Pages,
    git: Option<git::GitWorkspace>,
    comparison_documents: BTreeSet<u64>,
    git_gutter: Option<git_gutter::Gutter>,
    other_pages: BTreeMap<u64, Pages>,
    page_drag: Option<u64>,
    panes: Option<DocumentPanes>,
    pane_zoomed: bool,
    stack: stack::StackState,
    searches: workspace_search::SearchCache,
    hits: DocumentHits,
    pub(crate) statuslines: crate::statusline::Statuslines,
    width: u16,
    height: u16,
    terminal_background: Option<[u8; 3]>,
    terminal_unfocused: bool,
    // A view can arrive before its document is fully transferred.
    positions: BTreeMap<(u64, u64), DeferredView>,
    host_document: Option<u64>,
    discarding_scratch: BTreeMap<u64, u64>,
    initial_lines: BTreeMap<(u64, u64), (usize, CursorNavigation)>,
    jump_generation: u64,
    document_jump: Option<DocumentJump>,
    result_loading: result_loading::ResultLoading,
    prompt: Option<PromptTarget>,
    clipboard: Option<(TextTarget, ClipboardRead, CursorNavigation)>,
    review: review::ReviewDrafts,
    submitted_prompt: Option<SubmittedPrompt>,
    page_count: CommandCount,
}

fn host_view(state: &SessionSnapshot) -> Option<&ViewSnapshot> {
    state
        .views
        .iter()
        .find(|view| Some(view.view_id) == state.focused_view)
}

fn is_document(state: &SessionSnapshot, buffer: u64) -> bool {
    state
        .buffers
        .iter()
        .any(|summary| summary.id == buffer && summary.kind.is_document())
}

fn is_workspace_document(state: &SessionSnapshot, buffer: u64) -> bool {
    state.workspace.buffers.contains(&buffer)
        || state.client_actions.iter().any(|action| {
            matches!(action.kind, ClientActionKind::Open { buffer_id } if buffer_id == buffer)
        })
}

fn position(view: &ViewSnapshot) -> Option<DocumentViewState> {
    let ViewSelection::Text { ranges, primary } = &view.selection else {
        return None;
    };
    Some(DocumentViewState {
        ranges: ranges.clone(),
        primary: *primary,
        mode: view.mode.clone(),
        scroll: view.scroll,
        horizontal_scroll: view.horizontal_scroll,
        wrapped_anchor: None,
    })
}

fn document_area(width: u16, height: u16) -> PreviewArea {
    PreviewArea {
        x: 0,
        y: 0,
        width: width.into(),
        height: height.saturating_sub(1).into(),
    }
}

pub(super) fn page_count_digit(name: &str) -> Option<u8> {
    name.strip_prefix("data.count-")?.parse().ok()
}

struct WorkbenchKeys {
    focused_scope: Option<KeyScopeId>,
    scopes: Vec<KeyScopeId>,
    mode: ModeId,
    git_operations: std::ops::Range<usize>,
    prefix_target: Option<PrefixTarget>,
}

impl WorkbenchKeys {
    fn context<'a>(&'a self, command_buffer_kind: Option<&'a str>) -> KeyContext<'a> {
        let operations = &self.scopes[self.git_operations.clone()];
        KeyContext {
            scopes: &self.scopes,
            mode: self.mode,
            command_buffer_kind,
            focused_scope: self.focused_scope,
            prefix_target: self.prefix_target,
            hint_group: (!operations.is_empty()).then_some(("Git operations", operations)),
        }
    }
}

impl Workbench {
    pub(super) fn set_catalog(&mut self, catalog: BindingCatalog) {
        if self.pages.configure_outline(&catalog) {
            self.pages.reconcile_outline_backend();
            for pages in self.other_pages.values_mut() {
                pages.reconcile_outline_backend();
            }
        }
        self.editor
            .set_catalog(catalog, self.pages.identities().clone());
    }

    pub(super) const fn set_terminal_focused(&mut self, focused: bool) -> bool {
        let unfocused = !focused;
        std::mem::replace(&mut self.terminal_unfocused, unfocused) != unfocused
    }

    pub(super) fn set_terminal_background(&mut self, color: Option<[u8; 3]>) -> bool {
        std::mem::replace(&mut self.terminal_background, color) != color
    }

    fn active_document(&self, state: &SessionSnapshot) -> Option<DocumentPane> {
        if state.prompt.is_some() || self.git_sidebar_focused() {
            return None;
        }
        match self.active_surface() {
            PaneSurface::EditorDocument(pane) => Some(pane),
            PaneSurface::Page => None,
            PaneSurface::Excerpts(id) => self.excerpt_document(id),
            PaneSurface::ProjectDiff => self.git_project_document(self.active_pane()?),
            PaneSurface::Document { .. }
            | PaneSurface::Comparison
            | PaneSurface::PendingComparison => {
                let pane = self.active_pane()?;
                ((host_view(state).is_none() || self.host_document.is_some())
                    && is_document(state, pane.buffer_id))
                .then_some(pane)
            }
            PaneSurface::Manager(_) | PaneSurface::GitSidebar | PaneSurface::Hidden => None,
        }
    }

    fn language_commands(
        &self,
        pane: DocumentPane,
        state: &SessionSnapshot,
    ) -> LanguageCapabilities {
        let Some(buffer) = state
            .buffers
            .iter()
            .find(|buffer| buffer.id == pane.buffer_id)
        else {
            return LanguageCapabilities::default();
        };
        let surface = self.active_surface();
        let writable = self
            .documents
            .text(pane.buffer_id)
            .is_some_and(|text| !text.readonly());
        let file =
            matches!(surface, PaneSurface::Document { buffer_id } if buffer_id == pane.buffer_id);
        let workspace = self.workspace_available();
        let editable = workspace
            && writable
            && !self.documents.is_reloading(pane.buffer_id)
            && match surface {
                PaneSurface::Excerpts(id) => self.excerpt_document(id) == Some(pane),
                PaneSurface::Comparison | PaneSurface::ProjectDiff => {
                    self.git_worktree_pane() == Some(pane)
                }
                _ => file,
            };

        LanguageCapabilities {
            definition: workspace && buffer.language.definition,
            symbol_name: workspace && buffer.language.symbol_name,
            references: workspace && buffer.language.references,
            code_action: editable && buffer.language.code_action,
            format: editable && buffer.language.format,
            inlay_hints: writable && file && buffer.language.inlay_hints,
        }
    }

    pub(super) fn format_source(&self, state: &SessionSnapshot) -> Option<LanguageSource> {
        let pane = self.active_document(state)?;
        if !self.language_commands(pane, state).format {
            return None;
        }
        self.documents.language_source(pane)
    }

    fn exit_buffer(pane: DocumentPane, state: &SessionSnapshot) -> u64 {
        if is_workspace_document(state, pane.buffer_id) {
            pane.buffer_id
        } else {
            // A staged comparison can display a snapshot outside the workspace.
            state.workspace.current.unwrap_or(pane.buffer_id)
        }
    }

    pub(super) fn is_last_document_pane(&self, buffer_id: u64, state: &SessionSnapshot) -> bool {
        self.active_pane()
            .is_some_and(|pane| Self::exit_buffer(pane, state) == buffer_id)
            && is_document(state, buffer_id)
            && self
                .panes
                .as_ref()
                .is_some_and(|panes| panes.panes().len() == 1)
    }

    fn uses_page_count(&self) -> bool {
        self.git_sidebar_focused()
            || self.pages.scope().is_some()
            || self.active_manager().is_some()
    }

    fn command_count(&self, state: &SessionSnapshot) -> CommandCount {
        if let Some(draft) = self.active_draft() {
            draft.text.view(layer::VIEW).command_count()
        } else if let Some((text, _)) = self.active_git_baseline() {
            text.view(BASELINE_VIEW).command_count()
        } else if let Some(pane) = self.active_document(state) {
            self.documents.command_count(pane.buffer_id, pane.view_id)
        } else if self.uses_page_count() {
            self.page_count
        } else {
            CommandCount::default()
        }
    }

    fn cancel_active_command(&mut self, state: &SessionSnapshot) {
        if let Some(draft) = self.active_draft_mut() {
            draft.text.cancel_pending_command(layer::VIEW);
        } else if let Some((text, _)) = self.active_git_baseline_mut() {
            text.cancel_pending_command(BASELINE_VIEW);
        } else if let Some(pane) = self.active_document(state) {
            self.documents
                .edit_existing_view(pane.buffer_id, pane.view_id, |text| {
                    text.cancel_pending_command(pane.view_id);
                });
        } else if self.active_manager().is_some() {
            self.page_count.clear();
        } else if self.git_sidebar_focused() {
            self.page_count.clear();
            self.git.as_mut().unwrap().pages.take_register();
        } else if self.pages.scope().is_some() {
            self.page_count.clear();
            self.pages.take_register();
            if let Some((text, view)) = self.pages.preview_text() {
                text.cancel_pending_command(view);
            }
        }
    }

    fn command_buffer_kind<'a>(&'a self, state: &'a SessionSnapshot) -> Option<&'a str> {
        if self.active_manager().is_some() {
            Some("stack-manager")
        } else if self.git_sidebar_focused() {
            Some("git-sidebar")
        } else if self.active_draft().is_some() || self.active_document(state).is_some() {
            None
        } else {
            self.pages
                .command_buffer_kind()
                .or_else(|| host_view(state).and_then(|view| view.command_buffer_kind.as_deref()))
        }
    }

    fn focused_filter_list(&self) -> Option<(PageId, Option<u64>)> {
        if self.active_draft().is_some() || self.editor.help_focused() {
            return None;
        }
        let pages = if self.git_sidebar_focused() {
            &self.git.as_ref().unwrap().pages
        } else {
            &self.pages
        };
        pages.filter_target_id(self.editor.catalog())
    }

    fn focused_pages_mut(&mut self) -> &mut Pages {
        if self.git_sidebar_focused() {
            &mut self.git.as_mut().unwrap().pages
        } else {
            &mut self.pages
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The scope precedence is visible in one place, from drafts and focused Git surfaces to the active document and host fallback."
    )]
    fn focused_key_context(
        &self,
        state: &SessionSnapshot,
    ) -> (Vec<KeyScopeId>, ModeId, Option<DocumentPane>) {
        let identities = self.pages.identities();
        let scope_id = |name: &str| identities.intern_scope(name);
        let mode_id = |name: &str| identities.intern_mode(name);
        if let Some(draft) = self.active_draft() {
            return (
                vec![scope_id("global"), scope_id("text")],
                mode_id(draft.mode()),
                None,
            );
        }
        if let Some(manager) = self.active_manager() {
            return (
                vec![
                    scope_id("global"),
                    scope_id("data"),
                    scope_id("stack-manager"),
                ],
                manager.mode(),
                None,
            );
        }
        if self.git_sidebar_focused() {
            let mode = self
                .git
                .as_ref()
                .unwrap()
                .pages
                .mode()
                .unwrap_or(ModeId::NORMAL);
            let mut scopes = vec![scope_id("global")];
            if self.focused_filter_list().is_some() {
                scopes.push(KeyScopeId::FILTER_LIST);
            }
            scopes.extend([
                scope_id("data"),
                scope_id("multi-buffer"),
                scope_id("git-sidebar"),
            ]);
            return (scopes, mode, None);
        }
        if let Some((text, _)) = self.active_git_baseline() {
            let mut scopes = vec![
                scope_id("global"),
                scope_id("text"),
                scope_id("git-diff-editor"),
            ];
            if self.active_git_project() {
                scopes.extend([scope_id("multi-buffer"), scope_id("git-project-diff")]);
            }
            let mode = self
                .git_project_selection_mode()
                .unwrap_or_else(|| text.view(BASELINE_VIEW).mode());
            return (scopes, mode_id(mode), None);
        }
        if let Some((scopes, mode)) = self
            .pages
            .key_context(self.editor.catalog(), !self.editor.help_focused())
        {
            return (scopes, mode, None);
        }
        if let Some(pane) = self.active_document(state) {
            let mut scopes = state
                .views
                .iter()
                .find(|view| view.buffer_id == pane.buffer_id)
                .map(|view| {
                    view.key_scopes
                        .iter()
                        .map(|name| scope_id(name))
                        .collect::<Vec<_>>()
                })
                .filter(|scopes| !scopes.is_empty())
                .unwrap_or_else(|| vec![scope_id("global"), scope_id("text")]);
            if self.active_git_comparison() {
                scopes.push(scope_id("git-diff-editor"));
                if self.active_git_project() {
                    scopes.extend([scope_id("multi-buffer"), scope_id("git-project-diff")]);
                }
            } else if let PaneSurface::Excerpts(id) = self.active_surface() {
                scopes.extend(self.stack.excerpts[&id].key_scopes().map(scope_id));
            } else if self.git_gutter_is_ready(pane, state) {
                scopes.push(scope_id("git-gutter"));
            }
            return (
                scopes,
                self.git_project_selection_mode()
                    .or_else(|| self.documents.mode(pane.buffer_id, pane.view_id))
                    .map_or(ModeId::NORMAL, mode_id),
                Some(pane),
            );
        }
        if state.prompt.is_none()
            && let PaneSurface::Excerpts(id) = self.active_surface()
        {
            let mut scopes = vec![scope_id("global"), scope_id("text")];
            scopes.extend(self.stack.excerpts[&id].key_scopes().map(scope_id));
            return (scopes, ModeId::NORMAL, None);
        }
        if state.prompt.is_none() && self.active_git_comparison() {
            let mut scopes = vec![
                scope_id("global"),
                scope_id("text"),
                scope_id("git-diff-editor"),
            ];
            if self.active_git_project() {
                scopes.push(scope_id("git-project-diff"));
            }
            return (
                scopes,
                self.git_project_selection_mode()
                    .map_or(ModeId::NORMAL, mode_id),
                None,
            );
        }
        let scopes = host_view(state).map_or_else(
            || vec![scope_id("global")],
            |view| {
                view.key_scopes
                    .iter()
                    .map(|name| scope_id(name))
                    .collect::<Vec<_>>()
            },
        );
        let mode = if state.prompt.is_some() {
            ModeId::PROMPT
        } else {
            host_view(state).map_or(ModeId::NORMAL, |view| mode_id(&view.mode))
        };
        (scopes, mode, None)
    }

    fn key_context(&self, state: &SessionSnapshot) -> WorkbenchKeys {
        let (mut scopes, mode, document) = self.focused_key_context(state);
        let focused_scope = scopes.last().copied();
        let scope_id = |name: &str| self.pages.identities().intern_scope(name);
        if let Some(pane) = document
            && let Some(index) = scopes.iter().position(|scope| *scope == scope_id("text"))
        {
            let commands = self.language_commands(pane, state);
            let language_scopes = [
                commands
                    .definition
                    .then_some(zess_protocol::DEFINITION_KEY_SCOPE),
                commands
                    .references
                    .then_some(zess_protocol::REFERENCES_KEY_SCOPE),
                commands
                    .code_action
                    .then_some(zess_protocol::CODE_ACTION_KEY_SCOPE),
                commands.format.then_some(zess_protocol::FORMAT_KEY_SCOPE),
                commands
                    .inlay_hints
                    .then_some(zess_protocol::INLAY_HINTS_KEY_SCOPE),
            ];
            let after_text = index + 1;
            scopes.splice(
                after_text..after_text,
                language_scopes.into_iter().flatten().map(scope_id),
            );
        }
        let can_change_layout = (scopes.contains(&scope_id("git-sidebar"))
            && self.git_project_visible())
            || (scopes.contains(&scope_id("git-diff-editor")) && self.active_git_comparison())
            || (!self.git_sidebar_focused() && self.pages.has_git_preview());
        if self.active_draft().is_none() && can_change_layout {
            scopes.push(scope_id("git-diff-layout"));
        }
        // Page bindings take precedence over defaults for a particular hunk or selection.
        let project_scope = scopes
            .iter()
            .position(|id| *id == scope_id("git-project-diff"))
            .map(|index| scopes.remove(index));
        let git_operations_start = scopes.len();
        if self.active_draft().is_none() && matches!(mode, ModeId::NORMAL | ModeId::SELECT) {
            self.git_operation_key_scopes(state, mode, &mut scopes);
        }
        let git_operations = git_operations_start..scopes.len();
        scopes.extend(project_scope);
        let prefix_target = project_scope
            .or_else(|| focused_scope.filter(|id| *id == scope_id("git-sidebar")))
            .map(PrefixTarget::Page)
            .or_else(|| document.map(PrefixTarget::Document));
        WorkbenchKeys {
            focused_scope,
            scopes,
            mode,
            git_operations,
            prefix_target,
        }
    }

    fn git_operation_key_scopes(
        &self,
        state: &SessionSnapshot,
        mode: ModeId,
        scopes: &mut Vec<KeyScopeId>,
    ) {
        use git::CursorHunk;

        let scope_id = |name: &str| self.pages.identities().intern_scope(name);
        if let Some(git) = self
            .git
            .as_ref()
            .filter(|_| scopes.contains(&scope_id("git-sidebar")))
        {
            let unstaged_files = git
                .pages
                .git_sidebar_selection_has_changes(DiffSide::Unstaged);
            let staged_files = git
                .pages
                .git_sidebar_selection_has_changes(DiffSide::Staged);
            if unstaged_files
                || staged_files
                || git
                    .pages
                    .git_sidebar_directory_has_changes(DiffSide::Unstaged)
                || git
                    .pages
                    .git_sidebar_directory_has_changes(DiffSide::Staged)
            {
                scopes.push(scope_id("git-sidebar-unstaged"));
            }
            if unstaged_files {
                scopes.push(scope_id("git-sidebar-discard"));
            }
            if staged_files {
                scopes.push(scope_id("git-sidebar-staged"));
            }
            return;
        }
        if !scopes.contains(&scope_id("git-diff-editor"))
            && !scopes.contains(&scope_id("git-gutter"))
        {
            return;
        }
        let target = if mode == ModeId::SELECT && !self.active_git_project() {
            self.git_selection_side(state).map(CursorHunk::Exact)
        } else {
            self.git_cursor_hunk(state)
        };
        let Some(target) = target else {
            return;
        };
        if mode == ModeId::NORMAL {
            scopes.push(match target {
                CursorHunk::Exact(DiffSide::Unstaged) if self.git_hunk_is_file_deletion() => {
                    scope_id("git-hunk-deleted-file")
                }
                CursorHunk::Exact(DiffSide::Unstaged) => scope_id("git-hunk-unstaged"),
                CursorHunk::Exact(DiffSide::Staged) => scope_id("git-hunk-staged"),
                CursorHunk::Overlap => scope_id("git-hunk-overlap"),
            });
            return;
        }
        if matches!(
            target,
            CursorHunk::Exact(DiffSide::Unstaged) | CursorHunk::Overlap
        ) {
            scopes.extend([
                scope_id("git-hunk-unstaged"),
                scope_id("git-selection-unstaged"),
            ]);
        }
        if matches!(
            target,
            CursorHunk::Exact(DiffSide::Staged) | CursorHunk::Overlap
        ) {
            scopes.extend([
                scope_id("git-hunk-staged"),
                scope_id("git-selection-staged"),
            ]);
        }
    }

    fn target(&self, state: &SessionSnapshot, register: Option<char>) -> Result<CommandTarget> {
        if self.git_sidebar_focused() {
            return self
                .git
                .as_ref()
                .unwrap()
                .pages
                .command_target(register)
                .context("Git sidebar is still loading");
        }
        ensure!(
            !self.pages.verifying_file_rows(),
            "wait for Files to finish loading"
        );
        if let Some(target) = self.pages.command_target(register) {
            return Ok(target);
        }
        ensure!(
            !self.active_git_project() || self.active_document(state).is_some(),
            "wait for the Git comparison to finish"
        );
        self.view_target(state)
    }

    fn view_target(&self, state: &SessionSnapshot) -> Result<CommandTarget> {
        if let Some(pane) = self.active_document(state) {
            if let Some(view) = state
                .views
                .iter()
                .find(|view| view.buffer_id == pane.buffer_id)
            {
                return Ok(CommandTarget::View {
                    view_id: view.view_id,
                    buffer_id: view.buffer_id,
                });
            }
            return Ok(CommandTarget::Document {
                buffer_id: pane.buffer_id,
            });
        }
        let view = host_view(state).context("no workspace view is active")?;
        Ok(CommandTarget::View {
            view_id: view.view_id,
            buffer_id: view.buffer_id,
        })
    }

    fn with_active_text<T>(
        &mut self,
        target: TextTarget,
        state: &SessionSnapshot,
        apply: impl FnOnce(&mut zess_text::TextBuffer, u64) -> T,
    ) -> Option<T> {
        match target {
            TextTarget::Draft => Some(apply(&mut self.active_draft_mut()?.text, layer::VIEW)),
            TextTarget::Preview(id)
                if self.active_draft().is_none() && self.pages.subscription() == Some(id) =>
            {
                let (text, view) = self.pages.preview_text()?;
                Some(apply(text, view))
            }
            TextTarget::GitBaseline(pane) if self.active_draft().is_none() => {
                let (text, active) = self.active_git_baseline_mut()?;
                (active == pane).then(|| apply(text, BASELINE_VIEW))
            }
            TextTarget::Document(pane)
                if self.active_draft().is_none()
                    && self.active_document(state) == Some(pane)
                    && !self.documents.is_reloading(pane.buffer_id) =>
            {
                self.documents
                    .edit_existing_view(pane.buffer_id, pane.view_id, |text| {
                        apply(text, pane.view_id)
                    })
            }
            _ => None,
        }
    }

    fn close_filter_prompt(&mut self) {
        if matches!(self.prompt, Some(PromptTarget::SearchFilter(_))) {
            self.notify_search_filter(PromptEvent::Cancel);
            return;
        }
        let Some(PromptTarget::Filter {
            page: (page_id, _),
            ref mut git_origin,
        }) = self.prompt
        else {
            return;
        };
        let git_origin = git_origin.take();
        self.prompt = None;
        if self.pages.active_page_id() == Some(page_id) {
            self.pages.abort_filter();
        } else if let Some(git) = &mut self.git
            && git.pages.active_page_id() == Some(page_id)
        {
            git.pages.abort_filter();
            if let Some(origin) = git_origin {
                self.restore_git_filter(&origin);
            }
        } else if let Some(pages) = self
            .other_pages
            .values_mut()
            .find(|pages| pages.active_page_id() == Some(page_id))
        {
            pages.abort_filter();
        }
        self.editor.close_external_prompt();
    }

    fn reconcile_filter_prompt(&mut self) {
        if let Some(PromptTarget::SearchFilter(edit)) = &self.prompt
            && self.active_search_layer() != Some(edit.layer)
        {
            self.close_filter_prompt();
        }
        if let Some(PromptTarget::Filter { page, .. }) = self.prompt
            && self.focused_filter_list() != Some(page)
        {
            self.close_filter_prompt();
        }
    }

    fn reconcile_text_prompt(&mut self, state: &SessionSnapshot) {
        self.reconcile_filter_prompt();
        if let Some(PromptTarget::CodeActions {
            ref query, version, ..
        }) = self.prompt
            && !self.code_action_source_is_current(query, version, state)
        {
            self.close_code_actions();
        }
        let Some(PromptTarget::Text(target, kind, _)) = self.prompt else {
            return;
        };
        let pending = self.with_active_text(target, state, |text, view| text.pending_prompt(view));
        if pending == Some(Some(kind)) {
            return;
        }
        if let TextTarget::Document(pane) = target {
            self.documents
                .edit_existing_view(pane.buffer_id, pane.view_id, |text| {
                    if text.pending_prompt(pane.view_id) == Some(kind) {
                        text.cancel_pending_command(pane.view_id);
                    }
                });
        }
        self.prompt = None;
        self.editor.close_external_prompt();
    }

    pub(super) fn synchronize(&mut self, state: &SessionSnapshot) -> Vec<Effect> {
        self.searches
            .retain(|(layer, _), _| self.stack.excerpts.contains_key(layer));
        self.pages.set_workspace(state.workspace_root.clone());
        if let Some(git) = &mut self.git {
            git.pages.set_workspace(state.workspace_root.clone());
        }
        for pages in self.other_pages.values_mut() {
            pages.set_workspace(state.workspace_root.clone());
        }
        let documents = state
            .buffers
            .iter()
            .filter_map(|summary| summary.kind.is_document().then_some(summary.id))
            .collect::<Vec<_>>();
        if let Some(layer) = self.stored_document_editor()
            && (!documents.contains(&layer.pane().buffer_id)
                || (matches!(layer, DocumentEditor::File(_))
                    && is_workspace_document(state, layer.pane().buffer_id)))
        {
            self.page_document_closed(layer.pane().buffer_id);
        }
        if let Some(old) = self.host_document
            && !documents.contains(&old)
        {
            self.host_document = host_view(state).map(|view| view.buffer_id);
        }
        for id in self.documents.retain(&documents) {
            self.stack.invalidate_document(id);
            if self.pages.finish_document_stage(id, None) {
                self.refresh_git_file_views();
            }
        }
        self.retain_git_gutter(state, &documents);
        self.positions
            .retain(|(buffer, _), _| documents.contains(buffer));
        self.initial_lines
            .retain(|(buffer, _), _| documents.contains(buffer));
        let host = host_view(state);
        let host_text = host.filter(|view| documents.contains(&view.buffer_id));
        if let Some(view) = host_text {
            if self.host_document != Some(view.buffer_id) && self.workspace_available() {
                let panes = self
                    .panes
                    .get_or_insert_with(|| DocumentPanes::new(view.view_id, view.buffer_id));
                panes.activate_buffer(view.buffer_id);
                self.host_document = Some(view.buffer_id);
            }
        } else if host.is_some() {
            self.host_document = None;
        }
        if let Some(panes) = &mut self.panes {
            let replacement = host_text.map(|view| view.buffer_id).or_else(|| {
                state
                    .workspace
                    .current
                    .filter(|buffer| documents.contains(buffer))
            });
            if let Some(replacement) = replacement {
                for pane in panes.panes() {
                    if !documents.contains(&pane.buffer_id) {
                        panes.replace_buffer(pane.buffer_id, replacement);
                    }
                }
            }
            let active = panes.active().buffer_id;
            self.pages
                .set_source_buffer(documents.contains(&active).then_some(active));
            for pane in panes.panes() {
                if !documents.contains(&pane.buffer_id) {
                    continue;
                }
                self.documents.open(pane.buffer_id);
                if self
                    .documents
                    .view_state(pane.buffer_id, pane.view_id)
                    .is_none()
                    && let Some(initial) = state
                        .views
                        .iter()
                        .find(|v| v.buffer_id == pane.buffer_id)
                        .and_then(position)
                {
                    self.positions
                        .entry((pane.buffer_id, pane.view_id))
                        .or_insert_with(|| initial.into());
                }
            }
        }
        // A file read can finish before the session replaces the initial scratch view.
        let effects = self.restore_loaded_views();
        self.reconcile_text_prompt(state);
        effects
    }

    fn restored_page_document(
        saved: &WorkspaceView,
        state: &SessionSnapshot,
    ) -> Option<(u64, DocumentPane)> {
        let layer = saved.page_document?;
        (is_document(state, layer.buffer_id) && !is_workspace_document(state, layer.buffer_id))
            .then_some((
                layer.layer_id,
                DocumentPane {
                    view_id: layer.previous.view_id,
                    buffer_id: layer.buffer_id,
                },
            ))
    }

    pub(super) fn restore(&mut self, saved: &WorkspaceView, state: &SessionSnapshot) -> Result<()> {
        self.pane_zoomed = false;
        self.searches.clear();
        self.cancel_search_resolution();
        self.pages = self.pages.sibling();
        self.pages.restore_page_watermarks(&saved.page_watermarks);
        self.pages.take_requests();
        self.other_pages.clear();
        self.restore_stacks(saved, state)?;
        let active = self.active_pane().map_or(0, |pane| pane.view_id);
        let layout = self.panes.as_ref().map_or_default(DocumentPanes::panes);
        let views = layout
            .iter()
            .map(|pane| pane.view_id)
            .filter(|&id| id != active);
        for view_id in std::iter::once(active).chain(views) {
            use zess_protocol::workspace_view::{LayerContent, pages::PageWorkspace};

            let pages = if view_id == active {
                &mut self.pages
            } else {
                let mut pages = self.pages.sibling();
                pages.set_focused(false);
                self.other_pages.entry(view_id).or_insert(pages)
            };
            let source = layout.iter().find(|item| item.view_id == view_id);
            pages.set_source_buffer(source.map(|item| item.buffer_id));

            let layers = self
                .stack
                .layers
                .get(&view_id)
                .map_or(&[][..], Vec::as_slice);
            let mut workspace = PageWorkspace::default();
            if let Some(saved) = saved.pages.iter().find(|item| item.view_id == view_id) {
                workspace.cached.clone_from(&saved.cached);
                workspace.inactive_tabs.clone_from(&saved.inactive_tabs);
            }
            workspace.stack = layers
                .iter()
                .filter_map(|layer| match &layer.content {
                    LayerContent::Page(position) => Some(position.as_ref().clone()),
                    _ => None,
                })
                .collect();
            if workspace.positions().next().is_none() {
                continue;
            }
            let covered = !matches!(
                stack::visible_layer(layers).map(|layer| &layer.content),
                Some(LayerContent::Page(_))
            );
            workspace.suspended = covered;
            workspace.modified_models = workspace
                .positions()
                .map(zess_protocol::workspace_view::PagePosition::model_id)
                .filter(|id| saved.modified_models.contains(id))
                .collect();
            pages.restore(workspace);
        }

        self.review.drafts.clone_from(&saved.review_drafts);
        self.restore_editor_history();
        self.sync_git_stack();
        self.reconcile_text_prompt(state);
        Ok(())
    }

    pub(super) const fn workspace_view_ready(&self) -> bool {
        self.positions.is_empty() && self.initial_lines.is_empty() && self.document_jump.is_none()
    }

    pub(super) fn workspace_view(&self, state: &SessionSnapshot) -> WorkspaceView {
        let mut saved = WorkspaceView {
            text_panes: self.persistent_git_panes(state),
            layer_watermark: self.stack.next_id,
            page_watermarks: self.pages.page_watermarks(),
            draft: self.stack.draft().map(|(id, draft)| draft.snapshot(id)),
            review_drafts: self.review.drafts.clone(),
            ..Default::default()
        };
        self.snapshot_stacks(&mut saved);
        if let Some((layer_id, layer)) = self.stack.document_editor()
            && let Some(panes) = &mut saved.text_panes
        {
            let pane = layer.pane();
            if let Some(previous) = panes.get(pane.view_id) {
                saved.page_document = Some(DocumentLayer {
                    layer_id,
                    buffer_id: pane.buffer_id,
                    previous,
                });
                saved.page_document_position =
                    self.documents.view_state(pane.buffer_id, pane.view_id);
                if self.fullscreen_pane() == Some(pane) {
                    panes.set_buffer(pane.view_id, pane.buffer_id);
                }
            }
        }
        saved
    }

    pub(super) fn focus_opened(&mut self, state: &SessionSnapshot) {
        if let Some(view) = host_view(state).filter(|v| is_document(state, v.buffer_id)) {
            if self.fullscreen_pane().is_some() {
                return;
            }
            if let Some(pane) = self.active_pane() {
                self.visit_document(pane.view_id, view.buffer_id);
            }
            let panes = self
                .panes
                .get_or_insert_with(|| DocumentPanes::new(view.view_id, view.buffer_id));
            panes.activate_buffer(view.buffer_id);
            self.documents.open(view.buffer_id);
            self.pages.set_source_buffer(Some(view.buffer_id));
            self.host_document = Some(view.buffer_id);
        }
    }

    fn is_discarding_scratch(&self, state: &SessionSnapshot, buffer_id: u64) -> bool {
        self.discarding_scratch.contains_key(&buffer_id)
            || (self.documents.is_reloading(buffer_id)
                && state.buffers.iter().any(|buffer| {
                    buffer.id == buffer_id && matches!(buffer.kind, BufferKind::Text { path: None })
                }))
    }

    fn discard_unused_scratch(
        &mut self,
        buffer_id: u64,
        replacement: u64,
        state: &SessionSnapshot,
    ) -> Option<Effect> {
        let in_use = self
            .panes
            .as_ref()
            .is_some_and(|panes| panes.panes().iter().any(|pane| pane.buffer_id == buffer_id))
            || self
                .stored_document_editor()
                .is_some_and(|layer| layer.pane().buffer_id == buffer_id);
        let discard = !in_use
            && state.buffers.iter().any(|buffer| {
                buffer.id == buffer_id
                    && matches!(&buffer.kind, BufferKind::Text { path: None })
                    && !buffer.modified
            })
            && self.documents.modified(buffer_id) != Some(true);
        if !discard {
            return None;
        }
        if self.stack.layers.values().flatten().any(|layer| {
            matches!(layer.content,
            zess_protocol::workspace_view::LayerContent::Document{buffer_id:id,..} if id==buffer_id)
        }) {
            return None;
        }
        self.discarding_scratch.insert(buffer_id, replacement);
        Some(Effect::Command(CommandAction::DiscardScratch {
            buffer_id,
            replacement,
        }))
    }

    pub(super) fn document_opened(
        &mut self,
        view_id: u64,
        buffer_id: u64,
        state: &SessionSnapshot,
    ) -> Option<Effect> {
        if !is_document(state, buffer_id) {
            return None;
        }
        let panes = self.panes.as_mut()?;
        let previous = panes.get(view_id);
        let Some(previous) = previous else {
            let replacement = panes.active().buffer_id;
            return self.discard_unused_scratch(buffer_id, replacement, state);
        };
        if self
            .stack
            .layers
            .get(&view_id)
            .and_then(|layers| layers.last())
            .is_some_and(|layer| self.stack.is_editor(layer.id))
        {
            return self.discard_unused_scratch(buffer_id, previous.buffer_id, state);
        }
        let replace_scratch = self.stack.is_initial_document(view_id)
            && self
                .pages_mut(view_id)
                .is_some_and(|pages| pages.is_empty())
            && previous.buffer_id != buffer_id
            && state.buffers.iter().any(|buffer| {
                buffer.id == previous.buffer_id
                    && matches!(buffer.kind, BufferKind::Text { path: None })
                    && !buffer.modified
            })
            && self.documents.modified(previous.buffer_id) != Some(true);
        if replace_scratch {
            self.stack.forget(view_id);
        } else {
            self.visit_document(view_id, buffer_id);
        }
        self.panes.as_mut().unwrap().set_buffer(view_id, buffer_id);
        self.initialize_stack(DocumentPane { view_id, buffer_id });
        self.documents.open(buffer_id);
        if let Some(pages) = self.pages_mut(view_id) {
            pages.set_source_buffer(Some(buffer_id));
        }
        self.reconcile_text_prompt(state);
        self.discard_unused_scratch(previous.buffer_id, buffer_id, state)
    }

    fn jump_source(&mut self, pane: DocumentPane) -> JumpSource {
        JumpSource {
            pane,
            generation: self.jump_generation,
            navigation: self.begin_jump(),
        }
    }

    fn jump_source_is_current(&self, source: &JumpSource) -> bool {
        self.workspace_available()
            && source.generation == self.jump_generation
            && self.active_pane() == Some(source.pane)
            && source
                .navigation
                .source()
                .is_none_or(|origin| self.jump_origin_is_current(origin))
    }

    fn apply_document_jump(&mut self, state: &SessionSnapshot) -> Result<()> {
        let Some(jump) = self.document_jump.take() else {
            return Ok(());
        };
        let DocumentJump {
            ref source,
            buffer_id,
            destination,
            version,
        } = jump;
        if !self.jump_source_is_current(source) || !is_document(state, buffer_id) {
            return Ok(());
        }
        match self.documents.synchronized_version(buffer_id) {
            Some(actual) if actual > version => {
                if matches!(destination, JumpDestination::Lines { .. }) {
                    anyhow::bail!("The source changed while opening.");
                }
                return Ok(());
            }
            Some(actual) if actual == version => {}
            _ => {
                if self.documents.contains(buffer_id)
                    || self.documents.is_waiting_for_document(buffer_id)
                {
                    self.document_jump = Some(jump);
                }
                return Ok(());
            }
        }
        let view = source.pane.view_id;
        let selection = match destination {
            JumpDestination::Position(_) => None,
            JumpDestination::Lines {
                start_line,
                end_line,
            } => {
                let doc = self
                    .documents
                    .text(buffer_id)
                    .context("Source unavailable")?;
                ensure!(
                    start_line > 0 && start_line <= end_line && end_line <= doc.line_count(),
                    "The selected lines are no longer available."
                );
                Some(zess_text::Selection::single(
                    doc.line_to_char(start_line - 1),
                    doc.line_to_char(end_line),
                ))
            }
        };
        self.visit_jump_document(view, buffer_id)?;
        if let Some(selection) = selection {
            self.documents.edit(buffer_id, view, |doc| {
                doc.restore_selection(view, selection);
                Ok(TextEffect::default())
            })?;
        } else if let JumpDestination::Position(Some(position)) = destination {
            self.documents.edit(buffer_id, view, |doc| {
                doc.select_at(view, position, false);
                Ok(TextEffect::default())
            })?;
        }
        self.finish_navigation(jump.source.navigation);
        Ok(())
    }

    fn document_location_opened(
        &mut self,
        source: JumpSource,
        buffer_id: u64,
        position: Option<usize>,
        version: u64,
        state: &SessionSnapshot,
    ) -> Result<()> {
        self.start_document_jump(
            DocumentJump {
                source,
                buffer_id,
                destination: JumpDestination::Position(position),
                version,
            },
            state,
        )
    }

    fn start_document_jump(&mut self, jump: DocumentJump, state: &SessionSnapshot) -> Result<()> {
        if !self.jump_source_is_current(&jump.source) {
            return Ok(());
        }
        if !is_document(state, jump.buffer_id) {
            if matches!(jump.destination, JumpDestination::Lines { .. }) {
                anyhow::bail!("The source is unavailable.");
            }
            return Ok(());
        }
        self.documents.open(jump.buffer_id);
        self.document_jump = Some(jump);
        self.apply_document_jump(state)
    }

    fn language_jump_source_is_current(
        &self,
        source: &JumpSource,
        buffer_id: u64,
        version: u64,
        state: &SessionSnapshot,
    ) -> bool {
        self.jump_source_is_current(source)
            && self
                .active_document(state)
                .is_some_and(|pane| pane.buffer_id == buffer_id)
            && self.documents.synchronized_version(buffer_id) == Some(version)
    }

    pub(super) fn complete_document_jump(
        &mut self,
        source: JumpSource,
        outcome: &CommandOutcome,
        state: &SessionSnapshot,
    ) -> Result<bool> {
        let (buffer_id, position, version) = match *outcome {
            CommandOutcome::ReviewSourceOpened {
                buffer_id,
                version,
                start_line,
                end_line,
            } => {
                self.start_document_jump(
                    DocumentJump {
                        source,
                        buffer_id,
                        version,
                        destination: JumpDestination::Lines {
                            start_line,
                            end_line,
                        },
                    },
                    state,
                )?;
                return Ok(true);
            }
            CommandOutcome::DocumentLocationOpened {
                buffer_id,
                position,
                version,
            } => (buffer_id, position, version),
            CommandOutcome::DefinitionFound {
                source_buffer_id,
                source_version,
                buffer_id,
                position,
                version,
            } if self.language_jump_source_is_current(
                &source,
                source_buffer_id,
                source_version,
                state,
            ) =>
            {
                (buffer_id, Some(position), version)
            }
            _ => return Ok(false),
        };
        self.document_location_opened(source, buffer_id, position, version, state)?;
        Ok(true)
    }

    pub(super) fn cancel_document_jump(&mut self) {
        self.jump_generation += 1;
        self.cancel_project_entry();
        self.document_jump = None;
        self.result_loading.cancel_references();
        self.cancel_jump_replay();
    }

    pub(super) fn scratch_discard_result(&mut self, buffer_id: u64) {
        self.stack.invalidate_document(buffer_id);
        self.discarding_scratch.remove(&buffer_id);
    }

    pub(super) fn restart_client_notice(
        &self,
        state: &SessionSnapshot,
        saved: Option<&WorkspaceView>,
    ) -> Option<String> {
        // While synchronization is pending, defer the decision until the server confirms the view.
        if let Some((id, DocumentEditor::Page(pane))) = self.stack.document_editor()
            && saved.is_none_or(|view| {
                Self::restored_page_document(view, state) == Some((id, *pane))
                    && view.page_document_position.is_some()
            })
        {
            return self.document_leave_notice();
        }
        self.leave_notice(state)
    }

    fn document_leave_notice(&self) -> Option<String> {
        self.documents
            .closed_notice()
            .or_else(|| self.documents.conflict_notice())
    }

    pub(super) fn leave_notice(&self, state: &SessionSnapshot) -> Option<String> {
        if let Some(notice) = self.document_leave_notice() {
            return Some(notice);
        }
        let layer = self.stored_document_editor()?.pane();
        let modified = self.documents.is_modified(layer.buffer_id, state);
        modified.then(|| {
            if state.buffers.iter().any(|summary| {
                summary.id == layer.buffer_id && matches!(summary.kind, BufferKind::Draft { .. })
            }) {
                "Unsaved shared draft. Save with :w or close this view with :q! before leaving."
                    .into()
            } else {
                "Unsaved fullscreen file. Save with :w or discard with :q! before leaving.".into()
            }
        })
    }

    pub(super) fn detach_synchronized(&self) -> bool {
        !self.documents.has_pending()
            && !self.documents.has_closed_edits()
            && self.submitted_prompt.is_none()
            && !self.review.publishing()
            && self.discarding_scratch.is_empty()
    }

    pub(super) fn offline_leave_notice(&self, state: &SessionSnapshot) -> Option<String> {
        self.leave_notice(state).or_else(|| {
            (!self.detach_synchronized()
                || self.stored_draft().is_some()
                || !self.review.drafts.is_empty())
            .then(|| {
                "Workspace unavailable; reconnect to synchronize pending changes before leaving"
                    .into()
            })
        })
    }

    pub(super) fn set_pages_available(&mut self, available: bool) {
        self.pages.set_files_available(available);
        if let Some(git) = &mut self.git {
            git.pages.set_files_available(available);
        }
        for pages in self.other_pages.values_mut() {
            pages.set_files_available(available);
        }
    }

    pub(super) fn reconnect(&mut self) {
        self.cancel_document_jump();
        self.cancel_search_resolution();
        self.close_code_actions();
        self.documents.reconnect();
        self.pages.clear_cache();
        self.close_filter_prompt();
        self.refresh_git_file_views();
        if self.page_confirmation().is_some() {
            self.prompt = None;
            self.submitted_prompt = None;
            self.editor.close_external_prompt();
        }
        self.pages.take_requests();
        let mut panes = self
            .other_pages
            .values_mut()
            .chain([&mut self.pages])
            .collect::<Vec<_>>();
        panes.sort_unstable_by_key(|pages| pages.active_page_id());
        for pages in panes {
            pages.reconnect();
        }
        self.reconnect_git_sidebar();
        self.reconnect_git_gutter();
    }

    pub(super) fn begin_git_command(
        &mut self,
        id: zess_protocol::RequestId,
        action: &CommandAction,
    ) -> Result<bool> {
        let changed = self.pages.begin_git_command(
            id,
            action,
            self.editor.catalog(),
            self.git_patch_covers_file(action),
        )?;
        if matches!(
            action,
            CommandAction::ApplyPagePatch { .. }
                | CommandAction::ApplyProjectChanges { .. }
                | CommandAction::StageWorktreeDeletion { .. }
        ) {
            self.submit_git_project_patch(id);
        }
        if changed {
            self.refresh_git_file_views();
        }
        Ok(changed)
    }

    pub(super) fn finish_git_command(
        &mut self,
        id: zess_protocol::RequestId,
        outcome: Option<&zess_protocol::CommandOutcome>,
    ) -> bool {
        use zess_protocol::CommandOutcome;

        let (applied, scan) = match outcome {
            Some(CommandOutcome::GitUpdated { scan }) => (true, Some(*scan)),
            Some(CommandOutcome::Applied) => (true, None),
            _ => (false, None),
        };
        let changed = self.pages.finish_git_command(id, scan);
        if scan.is_some() {
            self.request_git_worktree_recovery();
        }
        let moved = self.finish_git_project_patch(git::PatchSource::Command(id), applied);
        if changed {
            self.refresh_git_file_views();
        }
        changed || moved
    }

    pub(super) fn poll_syntax(&mut self) -> bool {
        let stages = self.poll_optimistic_indexes();
        if stages {
            self.pages.project_document_stages(&self.documents);
            self.refresh_git_file_views();
        }
        let mut changed = stages
            | self.documents.poll_syntax()
            | self.pages.poll_syntax()
            | self.pages.poll_outline(&mut self.documents);
        for pages in self.other_pages.values_mut() {
            changed |= pages.poll_syntax() | pages.poll_outline(&mut self.documents);
        }
        changed |= self.poll_git_comparison();
        changed |= self.poll_git_gutter();
        changed
    }

    pub(super) fn apply_document(
        &mut self,
        event: DocumentEvent,
        state: &SessionSnapshot,
    ) -> Result<Vec<Effect>> {
        let loading_file = self
            .file_layer()
            .filter(|pane| self.documents.is_waiting_for_document(pane.buffer_id));
        let DocumentUpdate {
            notice,
            error,
            close,
            staged,
            stage_failed,
            saved,
        } = self.documents.receive(event);
        if let Some((buffer_id, sequence)) = saved {
            self.stack_document_saved(buffer_id, sequence);
        }
        let mut effects = notice.map(Effect::Notice).into_iter().collect::<Vec<_>>();
        effects.extend(error.map(Effect::Error));
        if let Some(pane) = loading_file
            && !self.documents.contains(pane.buffer_id)
            && !self.documents.is_waiting_for_document(pane.buffer_id)
        {
            self.close_document(
                pane.buffer_id,
                CloseTarget::Fullscreen(pane.view_id),
                true,
                state,
                &mut effects,
            )?;
        }
        if let Some(staged) = staged {
            self.advance_document_stage(staged.buffer_id, staged.advance_view, state);
            let previous = self.git_filter_selection();
            let path = git_gutter::file_path(state, staged.buffer_id);
            let scan = staged.git_worktree.as_ref().ok().map(|update| update.scan);
            let publication = match staged.git_worktree {
                Ok(update) => self.pages.receive_git_stage(update, path.as_deref()),
                Err(error) => {
                    effects.push(Effect::Error(error));
                    StageWorktreePublication::Current {
                        changes: GitWorktreeChanges::default(),
                        comparison_already_invalidated: false,
                    }
                }
            };
            if self.pages.finish_document_stage(staged.buffer_id, scan) {
                self.refresh_git_file_views();
            }
            self.request_git_worktree_recovery();
            match publication {
                StageWorktreePublication::Current {
                    changes,
                    comparison_already_invalidated,
                } => {
                    self.apply_git_worktree_changes(&changes);
                    self.update_git_comparison(
                        staged.buffer_id,
                        &staged.baseline,
                        staged.predicted_lines,
                        state,
                        !comparison_already_invalidated,
                    );
                }
                StageWorktreePublication::Revalidate(changes) => {
                    self.apply_git_worktree_changes(&changes);
                    self.revalidate_git_document_comparison(staged.buffer_id, state);
                }
            }
            self.refresh_open_git_project(state);
            self.follow_git_filter(previous);
            self.finish_git_project_patch(
                git::PatchSource::Document(staged.buffer_id),
                staged.advance_view.is_some(),
            );
        }
        if let Some(buffer) = stage_failed {
            effects.push(Effect::IndexWriteFailed);
            if self.pages.finish_document_stage(buffer, None) {
                self.refresh_git_file_views();
            }
            self.finish_git_project_patch(git::PatchSource::Document(buffer), false);
            self.revalidate_git_document_comparison(buffer, state);
        }
        self.prune_saved_git_worktree_comparisons(state);
        effects.extend(self.restore_loaded_views());
        self.restore_initial_lines()?;
        self.sync_excerpts()?;
        self.activate_git_project();
        self.finish_git_project_symbol(&mut effects);
        if let Err(error) = self.apply_document_jump(state) {
            effects.push(Effect::Error(zess_error::ErrorReport::capture(&error)));
        }
        if let Some((buffer_id, target)) = close {
            self.close_document(buffer_id, target, false, state, &mut effects)?;
        }
        self.reconcile_text_prompt(state);
        self.finish_stack_save(state, &mut effects)?;
        Ok(effects)
    }

    fn restore_loaded_views(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        for ((buffer, view), position) in std::mem::take(&mut self.positions) {
            if !self.documents.contains(buffer) {
                self.positions.insert((buffer, view), position);
                continue;
            }
            if let Err(error) = position.restore(&mut self.documents, buffer, view) {
                effects.push(Effect::Notice(format!(
                    "Could not restore document position: {error}"
                )));
            }
        }
        effects
    }

    fn jump_to_document_line(
        &mut self,
        buffer: u64,
        view: u64,
        line: usize,
        navigation: CursorNavigation,
    ) -> Result<()> {
        if !self.documents.contains(buffer) {
            self.initial_lines
                .insert((buffer, view), (line, navigation));
            return Ok(());
        }
        self.documents.edit(buffer, view, |doc| {
            doc.goto_line(view, line);
            Ok(TextEffect::default())
        })?;
        // A covered document keeps its position under a detached view ID. Only
        // a landing still mounted in the requested pane may update its history.
        if matches!(
            self.pane_surface(view),
            PaneSurface::Document { buffer_id } | PaneSurface::EditorDocument(DocumentPane { buffer_id, .. })
                if buffer_id == buffer
        ) {
            self.finish_navigation(navigation);
        }
        Ok(())
    }

    fn restore_initial_lines(&mut self) -> Result<()> {
        for ((buffer, view), (line, navigation)) in std::mem::take(&mut self.initial_lines) {
            self.jump_to_document_line(buffer, view, line, navigation)?;
        }
        Ok(())
    }

    fn request_stack_exit(
        &self,
        pane: DocumentPane,
        force: bool,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> bool {
        if !force {
            if let Some(notice) = self.review_exit_notice() {
                effects.push(Effect::Notice(notice.into()));
                return false;
            }
            if let Some(notice) = self.documents.closed_notice() {
                effects.push(Effect::Notice(notice));
                return false;
            }
            let (documents, models) =
                self.save_targets(self.stack.layers.values().flatten(), state);
            let unsaved = documents
                .values()
                .chain(models.values())
                .any(|&modified| modified)
                || state
                    .buffers
                    .iter()
                    .any(|buffer| self.documents.is_modified(buffer.id, state));
            if unsaved {
                effects.push(Effect::Notice(
                    "unsaved buffers; save them before quitting".into(),
                ));
                return false;
            }
        }
        let buffer_id = Self::exit_buffer(pane, state);
        let target = state
            .views
            .iter()
            .find(|view| view.buffer_id == buffer_id)
            .map_or(CommandTarget::Document { buffer_id }, |view| {
                CommandTarget::View {
                    view_id: view.view_id,
                    buffer_id,
                }
            });
        let action = CommandAction::Request {
            target,
            request: HostRequest::Action {
                name: if force { "quit!" } else { "quit" }.into(),
                argument: json!({}),
            },
        };
        effects.push(Effect::Command(action));
        true
    }

    fn text_effect(
        &mut self,
        target: impl Into<TextTarget>,
        effect: TextEffect,
        effects: &mut Vec<Effect>,
    ) {
        self.finish_text_input(target.into(), effect, CursorNavigation::Move, effects);
    }

    fn finish_text_input(
        &mut self,
        target: TextTarget,
        effect: TextEffect,
        navigation: CursorNavigation,
        effects: &mut Vec<Effect>,
    ) {
        if effect.changed
            && let TextTarget::Document(pane) = target
        {
            self.keep_edited_document(pane);
            if let Err(error) = self.sync_excerpts() {
                effects.push(Effect::Error(zess_error::ErrorReport::capture(&error)));
            }
        }
        if let TextTarget::Document(document) = target
            && let PaneSurface::Excerpts(id) = self.active_surface()
            && let Some(edits) = self.stack.excerpts.get_mut(&id)
            && edits.active_document() == document
        {
            edits.reveal();
        }
        if !effect.changed {
            self.promote_git_project_selection(target);
        } else if self.active_git_project() {
            self.cancel_git_project_hunk_jump();
        }
        if let Some(message) = effect.message {
            effects.push(Effect::Notice(message));
        }
        if let Some(text) = effect.clipboard {
            effects.push(Effect::ClipboardWrite {
                primary: false,
                text,
            });
        }
        if let Some(text) = effect.primary_clipboard {
            effects.push(Effect::ClipboardWrite {
                primary: true,
                text,
            });
        }
        if let Some(read) = effect.clipboard_read {
            effects.push(Effect::ClipboardRead {
                id: read.id,
                primary: read.register == '*',
            });
            self.clipboard = Some((target, read, navigation));
            return;
        }
        if let Some(kind) = effect.prompt {
            self.close_filter_prompt();
            self.prompt = Some(PromptTarget::Text(target, kind, navigation));
            self.editor.open_prompt(
                kind.prompt_label().into(),
                String::new(),
                &["global".into()],
                None,
            );
        } else if effect.jumped {
            self.finish_navigation(navigation);
        }
    }

    fn apply_paste_clipboard(
        &mut self,
        id: u64,
        result: Result<String>,
        state: &SessionSnapshot,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Some((target, read, origin)) = self.clipboard.take_if(|(_, read, _)| read.id == id)
            && let Some(outcome) = self.with_active_text(target, state, |buffer, view| {
                if !read.is_pending_in(buffer, view) {
                    return Ok(TextEffect::default());
                }
                buffer.complete_clipboard_read(view, read, result?)
            })
        {
            match outcome {
                Ok(effect) => self.finish_text_input(target, effect, origin, &mut effects),
                Err(error) => effects.push(Effect::Error(zess_error::ErrorReport::capture(
                    &error.context("paste from clipboard"),
                ))),
            }
        }
        effects
    }

    fn notify_filter_prompt(&mut self, event: PromptEvent, page: (PageId, Option<u64>)) {
        if matches!(event, PromptEvent::Cancel) || self.focused_filter_list() != Some(page) {
            self.close_filter_prompt();
            return;
        }
        let previous = self.git_filter_selection();
        let pages = if self.git_sidebar_focused() {
            &mut self.git.as_mut().unwrap().pages
        } else {
            &mut self.pages
        };
        if self.editor.filter_prompt_event(pages, event) {
            self.prompt = None;
        }
        self.follow_git_filter(previous);
    }

    fn notify_text_prompt(
        &mut self,
        target: TextTarget,
        kind: TextPromptKind,
        event: PromptEvent,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) {
        let text = self.editor.prompt_text().to_owned();
        let result = self.with_active_text(target, state, |buffer, view| match event {
            PromptEvent::Changed => buffer.preview_prompt(view, kind, &text),
            PromptEvent::Submit => buffer.submit_prompt(view, kind, &text),
            PromptEvent::Cancel => {
                buffer.cancel_pending_command(view);
                Ok(TextEffect::default())
            }
        });
        let effect = match result {
            None => return self.reconcile_text_prompt(state),
            Some(Err(error)) => return self.editor.set_prompt_error(error.to_string()),
            Some(Ok(effect)) => effect,
        };
        if matches!(event, PromptEvent::Changed) {
            return;
        }
        let Some(PromptTarget::Text(_, _, origin)) = self.prompt.take() else {
            unreachable!("the text prompt owns the pending search");
        };
        self.editor.reset_input();
        if !effect.jumped
            && let Some(origin) = origin.source()
            && let Err(error) = self.cancel_search_preview(origin, state)
        {
            effects.push(Effect::Error(zess_error::ErrorReport::capture(&error)));
        }
        self.finish_text_input(target, effect, origin, effects);
    }

    fn notify_prompt(
        &mut self,
        event: PromptEvent,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) {
        let Some(target) = &self.prompt else {
            return;
        };
        if self.submitted_prompt.is_some() {
            return;
        }
        match *target {
            PromptTarget::CodeActions {
                ref query,
                version,
                menu,
            } => {
                if matches!(event, PromptEvent::Submit)
                    && self.code_action_source_is_current(query, version, state)
                    && let Some(index) = self.editor.picker_selection()
                {
                    effects.push(Effect::Command(CommandAction::ApplyCodeAction {
                        menu,
                        index,
                    }));
                }
            }
            PromptTarget::Text(target, kind, _) => {
                return self.notify_text_prompt(target, kind, event, state, effects);
            }
            PromptTarget::ExcerptSearch(kind, _) => {
                return self.notify_excerpt_search(kind, event, state, effects);
            }
            PromptTarget::Filter { page, .. } => return self.notify_filter_prompt(event, page),
            PromptTarget::SearchFilter(_) => return self.notify_search_filter(event),
            PromptTarget::WorkspaceSearch => {
                let text = self.editor.prompt_text().to_owned();
                if matches!(event, PromptEvent::Submit) && !text.is_empty() {
                    if let Err(error) = zess_filter::compile_smart_regex(&text) {
                        self.editor.set_prompt_error(error.to_string());
                        return;
                    }
                    if let Err(error) = self.start_workspace_search(text) {
                        self.editor.set_prompt_error(error.to_string());
                        return;
                    }
                }
            }
            PromptTarget::Page {
                ref purpose,
                ref confirmation,
                ..
            } => {
                let text = self.editor.prompt_text().to_owned();
                let query_kind = match self.editor.query_kind().unwrap_or_default() {
                    QueryKind::Plain => FilterKind::Plain,
                    QueryKind::Glob => FilterKind::Glob,
                    QueryKind::Regex => FilterKind::Regex,
                };
                if matches!(event, PromptEvent::Changed) {
                    self.pages.prompt_changed(purpose, text, query_kind);
                } else {
                    let origin = confirmation.as_ref().map(|(id, _)| *id);
                    let pages = if origin.is_some_and(|id| self.git_sidebar_subscription(id)) {
                        &mut self.git.as_mut().unwrap().pages
                    } else {
                        &mut self.pages
                    };
                    if origin.is_none_or(|id| pages.subscription() == Some(id))
                        && let Some(action) = pages.submit_input(
                            purpose,
                            confirmation.as_ref().map(|(_, token)| token.clone()),
                            &text,
                            matches!(event, PromptEvent::Cancel),
                        )
                    {
                        if let CommandAction::PagePrompt {
                            subscription_id, ..
                        } = &action
                        {
                            self.submitted_prompt = Some(SubmittedPrompt {
                                subscription_id: *subscription_id,
                                purpose: purpose.clone(),
                                owner: PromptOwner::Minibuffer,
                            });
                        }
                        effects.push(Effect::Command(action));
                    }
                }
            }
        }
        if !matches!(event, PromptEvent::Changed) && self.submitted_prompt.is_none() {
            self.editor.reset_input();
            if let Some(PromptTarget::Page { navigation, .. }) = self.prompt.take()
                && matches!(event, PromptEvent::Submit)
            {
                self.finish_navigation(navigation);
            }
        }
    }

    pub(super) fn confirmation_active(&self, state: &SessionSnapshot) -> bool {
        self.page_confirmation().is_some() || host::confirmation(state).is_some()
    }

    fn page_confirmation(&self) -> Option<&str> {
        match &self.prompt {
            Some(PromptTarget::Page {
                purpose,
                confirmation: Some(_),
                ..
            }) => Some(purpose),
            _ => None,
        }
    }

    fn plugin_prompt(
        &mut self,
        purpose: String,
        text: String,
        mode: zess_plugin::MiniBufferMode,
        key_scope: Option<String>,
        confirmation: Option<String>,
    ) {
        self.close_filter_prompt();
        let scopes = if confirmation.is_some() {
            vec![zess_plugin::CONFIRMATION_KEY_SCOPE.into()]
        } else {
            let mut scopes = vec!["global".into(), "minibuffer".into()];
            scopes.extend(key_scope);
            scopes
        };
        let pages = if confirmation.is_some() {
            self.focused_pages_mut()
        } else {
            &mut self.pages
        };
        let Some(subscription) = pages.subscription() else {
            return;
        };
        pages.focus_changed();
        let query = mode.initial_query();
        let label = if query.is_some() || confirmation.is_some() {
            purpose.clone()
        } else if purpose == "diff-search"
            && let Some(kind) = self.pages.diff_search_kind()
        {
            kind.prompt_label().into()
        } else {
            format!("{purpose}: ")
        };
        self.editor.open_prompt(label, text, &scopes, query);
        let navigation =
            self.begin_navigation(purpose == "diff-search" && self.pages.is_git_history());
        self.prompt = Some(PromptTarget::Page {
            navigation,
            purpose,
            confirmation: confirmation.map(|token| (subscription, token)),
        });
    }

    pub(super) fn yank(&self, register: char, values: Vec<String>) -> Result<Vec<Effect>> {
        let mut effects = Vec::new();
        let count = values.len();
        if let Some(text) = self.documents.yank(register, values)? {
            effects.push(Effect::ClipboardWrite {
                primary: register == '*',
                text,
            });
        }
        effects.push(Effect::Notice(format!("yanked {count} selection(s)")));
        Ok(effects)
    }

    fn copy_source(
        &mut self,
        command: SourceCopyCommand,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        ensure!(
            self.active_draft().is_none() && !self.git_sidebar_focused(),
            "Copying source information requires a text buffer"
        );
        let git_path = if self.active_git_comparison() {
            if matches!(command, SourceCopyCommand::RelativePathWithLineRange) {
                self.cancel_active_command(state);
                return self.copy_git_line_range(effects);
            }
            Some(
                self.git_file_reference_path()
                    .context("Wait for the Git comparison to finish")?
                    .to_owned(),
            )
        } else {
            None
        };
        if let Some((target, view, text)) = self.git_copy_snapshot() {
            let effect = text.copy_source(view, command, git_path.as_deref())?;
            self.text_effect(target, effect, effects);
        } else {
            let pane = self
                .active_document(state)
                .context("Copying source information requires a text buffer")?;
            let mut effect = self.documents.edit(pane.buffer_id, pane.view_id, |text| {
                let document_path = text.path().and_then(std::path::Path::to_str);
                let relative_path = git_path.or_else(|| {
                    let path = document_path?;
                    let workspace = &state.workspace_root;
                    if workspace.is_empty() {
                        return None;
                    }
                    presentation::relative_title(path, workspace).map(str::to_owned)
                });
                text.copy_source(pane.view_id, command, relative_path.as_deref())
            })?;
            if matches!(command, SourceCopyCommand::SymbolName)
                && self.language_commands(pane, state).symbol_name
                && let Some(version) = self.documents.synchronized_version(pane.buffer_id)
                && let Some((row, column)) = self.documents.position(pane.buffer_id, pane.view_id)
                && let Some(word) = effect.clipboard.take()
            {
                effects.push(Effect::CopySymbolName {
                    position: zess_protocol::SymbolPosition {
                        buffer_id: pane.buffer_id,
                        version,
                        row,
                        column,
                    },
                    word,
                });
            }
            self.text_effect(pane, effect, effects);
        }
        Ok(())
    }

    fn host_request(
        &mut self,
        request: HostRequest,
        state: &SessionSnapshot,
        register: Option<char>,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        match request {
            HostRequest::Action { name, argument } => {
                self.native(&name, argument, state, effects)?;
            }
            HostRequest::MiniBuffer {
                purpose,
                text,
                mode,
                key_scope,
                confirmation,
            } => {
                self.plugin_prompt(purpose, text, mode, key_scope, confirmation);
            }
            HostRequest::Layer {
                purpose,
                text,
                inline,
            } if self.pages.subscription().is_some() => self.open_layer(purpose, &text, inline)?,
            HostRequest::Message { text } => effects.push(Effect::Notice(text)),
            HostRequest::Error { error } => effects.push(Effect::Error(error)),
            HostRequest::Yank { values, register } => {
                effects.extend(self.yank(register.unwrap_or('"'), values)?);
            }
            request @ HostRequest::OpenSource(_) => {
                self.require_workspace()?;
                let pane = self.active_pane().context("No active pane")?;
                let target = self.target(state, register)?;
                effects.push(Effect::DocumentJump {
                    source: self.jump_source(pane),
                    action: CommandAction::Request { target, request },
                });
            }
            HostRequest::FocusText { buffer_id, .. }
                if self.is_discarding_scratch(state, buffer_id) => {}
            HostRequest::FocusText { buffer_id, line } if is_document(state, buffer_id) => {
                self.require_workspace()?;
                let navigation = self.begin_jump();
                if let Some(pane) = self.active_pane() {
                    self.visit_jump_document(pane.view_id, buffer_id)?;
                    self.pages.set_source_buffer(Some(buffer_id));
                }
                if let Some(panes) = &mut self.panes {
                    panes.activate_buffer(buffer_id);
                    let view = panes.active().view_id;
                    self.documents.open(buffer_id);
                    self.jump_to_document_line(buffer_id, view, line, navigation)?;
                }
            }
            request => {
                if matches!(
                    request,
                    HostRequest::OpenBuffer { .. }
                        | HostRequest::Navigate { .. }
                        | HostRequest::Close
                ) {
                    self.require_workspace()?;
                }
                if matches!(
                    request,
                    HostRequest::OpenBuffer { focus: true, .. }
                        | HostRequest::Navigate {
                            navigation: Navigation::Push { focus: true, .. }
                        }
                ) {
                    return self.open_focused_page(&request, None);
                }
                if matches!(
                    request,
                    HostRequest::Close
                        | HostRequest::Navigate {
                            navigation: Navigation::Back
                        }
                ) && let Some(pane) = self.active_pane()
                    && self.close_page_layer(pane.view_id, false, state, effects)?
                {
                    return Ok(());
                }
                if !self.pages.request(&request, 1) {
                    let mut target = self.target(state, register)?;
                    if let HostRequest::BufferEvent { kind, event, .. } = &request
                        && self.pages.prepare_files_command(&mut target, kind, event)
                    {
                        return Ok(());
                    }
                    effects.push(Effect::Command(CommandAction::Request { target, request }));
                }
            }
        }
        Ok(())
    }

    pub(super) fn page_command_origin(
        &self,
        subscription_id: u64,
        selection: &zess_plugin::ItemSelection,
    ) -> Option<crate::pages::ItemJumpOrigin> {
        self.other_pages
            .values()
            .chain([&self.pages])
            .find(|pages| pages.subscription() == Some(subscription_id))?
            .item_jump_origin(Some(selection))
    }

    fn background_page(&self, subscription_id: u64) -> Option<u64> {
        self.other_pages
            .iter()
            .find(|(_, pages)| pages.subscription() == Some(subscription_id))
            .map(|(&view, _)| view)
    }

    fn modal_input_active(&self) -> bool {
        self.prompt.is_some()
            || self.editor.prompt_active()
            || self.active_draft().is_some()
            || self.editor.help_focused()
    }

    fn page_publication_request(
        &mut self,
        subscription_id: u64,
        request: HostRequest,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let sidebar = self.git_sidebar_subscription(subscription_id);
        let foreground = if matches!(
            request,
            HostRequest::MiniBuffer {
                confirmation: Some(_),
                ..
            }
        ) {
            self.focused_pages_mut().subscription() == Some(subscription_id)
        } else {
            self.pages.subscription() == Some(subscription_id)
        };
        match &request {
            HostRequest::Message { .. } | HostRequest::Error { .. } | HostRequest::Yank { .. } => {
                self.host_request(request, state, None, effects)?;
            }
            HostRequest::OpenSource(_)
                if self.modal_input_active()
                    || !matches!(
                        self.active_surface(),
                        PaneSurface::Page | PaneSurface::GitSidebar
                    )
                    || self.focused_pages_mut().subscription() != Some(subscription_id) => {}
            HostRequest::MiniBuffer { purpose, .. } | HostRequest::Layer { purpose, .. }
                if !foreground
                    || (self.modal_input_active()
                        && !self.submitted_prompt.as_ref().is_some_and(|pending| {
                            pending.subscription_id == subscription_id
                                && pending.purpose == *purpose
                        })) =>
            {
                let origin = if sidebar {
                    self.git.as_ref().map(|git| &git.pages)
                } else if self.pages.subscription() == Some(subscription_id) {
                    Some(&self.pages)
                } else {
                    self.background_page(subscription_id)
                        .map(|view| &self.other_pages[&view])
                };
                if let Some(CommandTarget::Page { input, .. }) =
                    origin.and_then(|pages| pages.command_target(None))
                {
                    effects.push(Effect::Command(CommandAction::PagePrompt {
                        subscription_id,
                        input,
                        purpose: purpose.clone(),
                        confirmation: match request {
                            HostRequest::MiniBuffer { confirmation, .. } => confirmation,
                            _ => None,
                        },
                        text: String::new(),
                        cancelled: true,
                    }));
                }
            }
            _ if foreground => {
                self.host_request(request, state, None, effects)?;
            }
            _ => {
                let Some(target) = self
                    .background_page(subscription_id)
                    .and_then(|view| self.other_pages[&view].command_target(None))
                else {
                    return Ok(());
                };
                effects.push(Effect::Command(CommandAction::Request { target, request }));
            }
        }
        Ok(())
    }

    fn page_effects(&mut self, state: &SessionSnapshot, effects: &mut Vec<Effect>) -> Result<()> {
        for request in self.pages.take_effects() {
            self.host_request(request, state, None, effects)?;
        }
        effects.extend(self.pages.take_actions().into_iter().map(Effect::Command));
        for pages in self.other_pages.values_mut() {
            for request in pages.take_effects() {
                match request {
                    HostRequest::Message { text } => effects.push(Effect::Notice(text)),
                    HostRequest::Error { error } => effects.push(Effect::Error(error)),
                    _ => {}
                }
            }
            effects.extend(pages.take_actions().into_iter().map(Effect::Command));
        }
        if let Some(git) = &mut self.git {
            effects.extend(git.pages.take_actions().into_iter().map(Effect::Command));
        }
        self.request_git_worktree_recovery();
        self.sync_stack_pages()?;
        self.finish_preview_navigation();
        self.finish_stack_save(state, effects)?;
        self.reconcile_filter_prompt();
        Ok(())
    }

    pub(super) fn apply_request(
        &mut self,
        request: HostRequest,
        state: &SessionSnapshot,
    ) -> Result<Vec<Effect>> {
        let mut effects = Vec::new();
        self.host_request(request, state, None, &mut effects)?;
        self.page_effects(state, &mut effects)?;
        Ok(effects)
    }

    fn page_document_opened(
        &mut self,
        subscription_id: u64,
        document: &PageDocument,
        source_item: Option<crate::pages::ItemJumpOrigin>,
        state: &SessionSnapshot,
    ) -> Result<bool> {
        let owner = self.background_page(subscription_id);
        let sidebar = self.git_sidebar_subscription(subscription_id);
        if (!sidebar && owner.is_none() && self.pages.subscription() != Some(subscription_id))
            || (document.fullscreen
                && (self.stack.has_editor() || (owner.is_some() && self.modal_input_active())))
        {
            return Ok(false);
        }
        if sidebar && !document.fullscreen {
            self.reveal_git_target(true, state)?;
            self.focus_git_project_editor();
        }
        let view = host_view(state).map_or(1, |view| view.view_id);
        let panes = self
            .panes
            .get_or_insert_with(|| DocumentPanes::new(view, document.buffer_id));
        let previous = owner
            .and_then(|view| panes.panes().into_iter().find(|pane| pane.view_id == view))
            .unwrap_or_else(|| panes.active());
        let navigation = if document.fullscreen {
            self.show_fullscreen(DocumentEditor::Page(DocumentPane {
                buffer_id: document.buffer_id,
                ..previous
            }));
            CursorNavigation::Move
        } else {
            let navigation = if sidebar {
                self.begin_jump()
            } else {
                self.begin_page_jump(previous, source_item)
            };
            if self
                .pane_pages(previous.view_id)
                .is_some_and(|pages| pages.is_workspace_search() || pages.is_git_history())
                || sidebar
            {
                self.visit_jump_document(previous.view_id, document.buffer_id)?;
            } else {
                self.visit_document(previous.view_id, document.buffer_id);
            }
            self.panes
                .as_mut()
                .unwrap()
                .set_buffer(previous.view_id, document.buffer_id);
            self.documents.open(document.buffer_id);
            navigation
        };
        self.jump_to_document_line(
            document.buffer_id,
            previous.view_id,
            document.line,
            navigation,
        )?;
        Ok(true)
    }

    pub(super) fn page_covered(&self, page_id: PageId) -> bool {
        self.other_pages
            .values()
            .chain([&self.pages])
            .any(|pages| pages.covers(page_id))
    }

    pub(super) fn apply_page_result(
        &mut self,
        page_id: PageId,
        origin: u64,
        navigation: Vec<Navigation>,
        document: Option<PageDocument>,
        source_item: Option<crate::pages::ItemJumpOrigin>,
        state: &SessionSnapshot,
    ) -> Result<Option<Vec<Effect>>> {
        let Some(subscription_id) = self
            .other_pages
            .values()
            .chain([&self.pages])
            .chain(self.git.as_ref().map(|git| &git.pages))
            .find_map(|pages| pages.command_result_subscription(page_id, origin))
        else {
            return Ok(None);
        };
        let mut effects = Vec::new();
        let mut applied = false;
        let mut source_item = source_item;
        for navigation in navigation {
            if let Navigation::Push { focus, .. } = &navigation {
                if *focus && let Some(view) = self.background_page(subscription_id) {
                    self.focus_pane(view);
                }
                if self.pages.subscription() == Some(subscription_id)
                    && (*focus || !self.git_sidebar_focused())
                {
                    self.open_focused_page(
                        &HostRequest::Navigate { navigation },
                        source_item.take(),
                    )?;
                    applied = true;
                    continue;
                }
            }
            if navigation == Navigation::Back
                && let Some(view) = self
                    .background_page(subscription_id)
                    .or_else(|| self.active_pane().map(|pane| pane.view_id))
                && self.close_page_layer(view, false, state, &mut effects)?
            {
                applied = true;
                break;
            }
            let pages = if let Some(view) = self.background_page(subscription_id) {
                self.other_pages.get_mut(&view).unwrap()
            } else if self.pages.subscription() == Some(subscription_id) {
                &mut self.pages
            } else {
                break;
            };
            applied |= pages.request(&HostRequest::Navigate { navigation }, 1);
        }
        if let Some(document) = document
            && is_document(state, document.buffer_id)
        {
            applied |= self.page_document_opened(subscription_id, &document, source_item, state)?;
        }
        if !applied {
            return Ok(None);
        }
        self.page_effects(state, &mut effects)?;
        self.reconcile_text_prompt(state);
        Ok(Some(effects))
    }

    pub(super) fn invalidate_resource_cache(
        &mut self,
        entries: &[PageCacheEntry],
        reason: ResourceCacheInvalidation,
    ) {
        for pages in self.other_pages.values_mut().chain([&mut self.pages]) {
            pages.invalidate_cache(entries, reason);
        }
    }

    fn apply_git_sidebar_update(
        &mut self,
        update: ResourceUpdate,
        state: &SessionSnapshot,
    ) -> Result<Vec<Effect>> {
        let mut effects = Vec::new();
        let subscription_id = update.subscription_id;
        match update.kind {
            ResourceUpdateKind::ProjectComparison {
                request_id,
                outcome,
            } => {
                self.complete_project_comparison(request_id, outcome, &state.workspace_root);
            }
            ResourceUpdateKind::GitComparison(_) => {
                let publication = self.git.as_mut().unwrap().pages.apply(update);
                let Some(outcome) = publication.git_comparison else {
                    return Ok(effects);
                };
                self.complete_git_comparison(outcome, state, &mut effects)?;
            }
            _ => {
                let publication = self.git.as_mut().unwrap().pages.apply(update);
                self.apply_git_worktree_changes(&publication.git_worktree_changes);
                if let Some(document) = publication.document
                    && !self.page_document_opened(
                        subscription_id,
                        &document,
                        publication.source_item,
                        state,
                    )?
                    && document.fullscreen
                {
                    effects.push(Effect::Command(CommandAction::ClosePageDocument {
                        buffer_id: document.buffer_id,
                        force: false,
                    }));
                }
                for request in publication.requests {
                    match request {
                        HostRequest::Action { name, argument } if name == "git.open-comparison" => {
                            self.git_open_from_sidebar(argument)?;
                        }
                        HostRequest::RefreshGitComparisons { paths } => {
                            self.invalidate_git_sidebar_comparison(paths.as_deref());
                        }
                        request @ HostRequest::MiniBuffer {
                            confirmation: Some(_),
                            ..
                        } => {
                            self.page_publication_request(
                                subscription_id,
                                request,
                                state,
                                &mut effects,
                            )?;
                        }
                        HostRequest::Message { text } => effects.push(Effect::Notice(text)),
                        HostRequest::Error { error } => effects.push(Effect::Error(error)),
                        _ => {}
                    }
                }
                self.update_git_project(state);
            }
        }
        self.page_effects(state, &mut effects)?;
        self.reconcile_text_prompt(state);
        Ok(effects)
    }

    pub(super) fn apply_resource(
        &mut self,
        update: ResourceUpdate,
        state: &SessionSnapshot,
    ) -> Result<Vec<Effect>> {
        if let ResourceUpdateKind::ResultDocuments {
            request_id,
            outcome,
            next,
        } = update.kind
        {
            return Ok(
                match self.results_resolved(request_id, outcome, next, state) {
                    Ok(()) => Vec::new(),
                    Err(error) => vec![Effect::Notice(error.to_string())],
                },
            );
        }
        let previous = self.git_filter_selection();
        let effects = self.apply_resource_update(update, state)?;
        self.follow_git_filter(previous);
        Ok(effects)
    }

    fn apply_resource_update(
        &mut self,
        update: ResourceUpdate,
        state: &SessionSnapshot,
    ) -> Result<Vec<Effect>> {
        let mut effects = Vec::new();
        if let Some(buffer_id) = update.kind.temporary_comparison_document() {
            self.comparison_documents.insert(buffer_id);
        }
        let subscription_id = update.subscription_id;
        if self.git_sidebar_subscription(subscription_id) {
            return self.apply_git_sidebar_update(update, state);
        }
        if matches!(update.kind, ResourceUpdateKind::ProjectComparison { .. }) {
            return Ok(effects);
        }
        if self.git_gutter_subscription(subscription_id) {
            let changes = self.apply_git_gutter_update(update, state);
            if self.apply_git_worktree_changes(&changes) {
                self.refresh_open_git_project(state);
            }
            return Ok(effects);
        }
        let searching_diff = self.pages.subscription() == Some(subscription_id)
            && matches!(&self.prompt, Some(PromptTarget::Page { purpose, .. }) if purpose == "diff-search")
            && self.pages.diff_search_kind().is_some();
        let publication = match self.background_page(subscription_id) {
            Some(view) => self.other_pages.get_mut(&view).unwrap().apply(update),
            None => self.pages.apply(update),
        };
        if self.pages.subscription() == Some(subscription_id) {
            self.resume_history_jump(state)?;
        }
        let git_changed = self.apply_git_worktree_changes(&publication.git_worktree_changes);
        if searching_diff && self.pages.diff_search_kind().is_none() {
            self.prompt = None;
            self.editor.close_external_prompt();
        }
        for request in publication.requests {
            match request {
                HostRequest::RefreshGitComparisons { paths } => {
                    self.invalidate_git_sidebar_comparison(paths.as_deref());
                }
                request => {
                    self.page_publication_request(subscription_id, request, state, &mut effects)?;
                }
            }
        }
        if git_changed {
            self.update_git_project(state);
        }
        if let Some(document) = publication.document
            && !self.page_document_opened(
                subscription_id,
                &document,
                publication.source_item,
                state,
            )?
        {
            if document.fullscreen {
                effects.push(Effect::Command(CommandAction::ClosePageDocument {
                    buffer_id: document.buffer_id,
                    force: false,
                }));
            }
            self.page_effects(state, &mut effects)?;
            return Ok(effects);
        }
        self.page_effects(state, &mut effects)?;
        self.reconcile_text_prompt(state);
        Ok(effects)
    }

    fn native(
        &mut self,
        name: &str,
        argument: Value,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let arg = match &argument["argument"] {
            Value::String(value) => Some(value.clone()),
            Value::Null => None,
            _ if self.active_manager().is_some()
                || name.starts_with("stack.")
                || RestartTarget::parse(name).is_some() =>
            {
                anyhow::bail!("expected a string command argument")
            }
            _ => None,
        };
        self.native_action(name, arg.as_deref(), || argument, state, effects)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The dispatch resolves layer, page, and comparison commands before routing native actions using the focused pane and document."
    )]
    fn native_action(
        &mut self,
        name: &str,
        arg: Option<&str>,
        payload: impl FnOnce() -> Value,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        if let Some(command) = WriteOrQuit::parse(name, arg)
            && self.write_or_quit(command, state, effects)?
        {
            return Ok(());
        }
        if let Some(command) = ReviewCommand::parse(name) {
            ensure!(
                arg.unwrap_or_default().is_empty(),
                "{name} takes no argument"
            );
            return self.review_command(command, state, effects);
        }
        if let Some(target) = RestartTarget::parse(name) {
            ensure!(
                arg.unwrap_or_default().is_empty(),
                "{name} takes no argument"
            );
            effects.push(Effect::Restart(target));
            return Ok(());
        }
        if let Some(command) = PaneCommand::parse(name) {
            ensure!(
                arg.unwrap_or_default().is_empty(),
                "{name} takes no argument"
            );
            return self.pane_command(command, state, effects);
        }
        if self.stack_command(name, arg, state, effects)? {
            return Ok(());
        }
        if name == "git" {
            effects.push(Effect::Command(CommandAction::Request {
                target: self.view_target(state)?,
                request: HostRequest::Action {
                    name: name.into(),
                    argument: payload(),
                },
            }));
            return Ok(());
        }
        let arg = arg.unwrap_or_default();
        if self.layer_command(name, effects)? {
            return Ok(());
        }
        if self.search_command(name, state, effects)? {
            return Ok(());
        }
        if name == "data.filter"
            && let Some(page) = self.focused_filter_list()
        {
            self.close_filter_prompt();
            let git_origin = self.begin_git_filter();
            self.page_count.clear();
            let query = self.focused_pages_mut().begin_filter();
            self.editor.open_filter_prompt(query);
            self.prompt = Some(PromptTarget::Filter { page, git_origin });
            return Ok(());
        }
        if name == "data.filter" && (self.pages.scope().is_some() || self.git_sidebar_focused()) {
            anyhow::bail!("the focused view does not support filtering items");
        }
        if self.excerpt_motion(name, state)? || self.excerpt_command(name, state, effects)? {
            return Ok(());
        }
        if self.git_native_command(name, state, effects)? {
            return Ok(());
        }
        if let Some(command) = SourceCopyCommand::from_command(name) {
            return self.copy_source(command.with_argument(Some(arg)), state, effects);
        }
        if name == "copy-session-id" {
            effects.push(Effect::CopySessionId);
            return Ok(());
        }
        if name == "session.manager.open" {
            effects.push(Effect::OpenSessionManager);
            return Ok(());
        }
        if name == "workspace.search.open" {
            self.require_workspace()?;
            self.cancel_search_resolution();
            self.close_filter_prompt();
            self.prompt = Some(PromptTarget::WorkspaceSearch);
            self.editor.open_prompt(
                "workspace search:".into(),
                String::new(),
                &["global".into(), "minibuffer".into()],
                None,
            );
            return Ok(());
        }
        if name == "workspace.search.close" {
            ensure!(
                self.pages.kind() == Some("workspace-search"),
                "workspace search is not active"
            );
            if let Some(pane) = self.active_pane() {
                self.close_page_layer(pane.view_id, false, state, effects)?;
            } else {
                self.pages.close(false);
            }
            return Ok(());
        }
        let doc = self.active_document(state);
        if let Some(direction) = DiagnosticDirection::from_command(name) {
            self.goto_diagnostic(direction, doc, state)?;
            return Ok(());
        }
        if let Some(pane) = doc
            && let Some(command) = TextCommand::parse(name)
        {
            self.apply_file_edit(pane, FileEdit::Command(command), effects)?;
            return Ok(());
        }
        if let Some(pane) = doc
            && self.git_gutter_command(name, pane, state)?
        {
            return Ok(());
        }
        let page_focused = self.pages.scope().is_some() && !self.git_sidebar_focused();
        if page_focused && self.focused_page_command(name, state, effects)? {
            return Ok(());
        }
        match name {
            "goto-file" => {
                self.require_workspace()?;
                let source = self.active_pane().context("no active document pane")?;
                let (source_path, references) = if let Some((text, _)) = self.active_git_baseline()
                {
                    (
                        self.git_file_reference_path().map(str::to_owned),
                        text.file_references(BASELINE_VIEW),
                    )
                } else if let Some(file_references) = self.pages.file_references() {
                    file_references
                } else {
                    let pane = doc.context("file navigation requires a text buffer")?;
                    let text = self
                        .documents
                        .text(pane.buffer_id)
                        .context("document has not loaded")?;
                    let path = self
                        .git_file_reference_path()
                        .map(str::to_owned)
                        .or_else(|| text.path().map(|path| path.to_string_lossy().into_owned()));
                    (path, text.file_references(pane.view_id))
                };
                self.cancel_active_command(state);
                ensure!(!references.is_empty(), "No file path in the selection");
                effects.push(Effect::DocumentJump {
                    source: self.jump_source(source),
                    action: CommandAction::OpenFileReferences {
                        source_path,
                        references,
                    },
                });
            }
            zess_protocol::FORMAT_COMMAND => {
                ensure!(arg.is_empty(), "{name} takes no argument");
                let source = self
                    .format_source(state)
                    .context("formatting requires an editable file with a formatter")?;
                self.cancel_active_command(state);
                effects.push(Effect::FormatDocument(source));
            }
            zess_protocol::CODE_ACTION_COMMAND | zess_protocol::TOGGLE_INLAY_HINTS_COMMAND => {
                ensure!(arg.is_empty(), "{name} takes no argument");
                let pane = doc.context("an editable file is required")?;
                let commands = self.language_commands(pane, state);
                self.cancel_active_command(state);
                if name == zess_protocol::CODE_ACTION_COMMAND {
                    ensure!(
                        commands.code_action,
                        "code actions require an editable file with a language server that supports them"
                    );
                    self.documents
                        .text_for_view(pane)
                        .context("document has not loaded")?;
                    let query = self
                        .code_action_query(pane)
                        .context("document has not loaded")?;
                    effects.push(Effect::CodeActions(query));
                } else {
                    ensure!(
                        commands.inlay_hints,
                        "no language server supports inlay hints for this document"
                    );
                    self.toggle_inlay_hints(pane, state);
                }
            }
            zess_protocol::GOTO_DEFINITION_COMMAND | zess_protocol::GOTO_REFERENCES_COMMAND => {
                self.require_workspace()?;
                let pane = doc.context("an editable file buffer is required")?;
                let commands = self.language_commands(pane, state);
                let references = name == zess_protocol::GOTO_REFERENCES_COMMAND;
                if references {
                    ensure!(
                        commands.references,
                        "no language server supports references for this document"
                    );
                } else {
                    ensure!(
                        commands.definition,
                        "no language server supports definitions for this document"
                    );
                }
                let (row, column) = self
                    .documents
                    .language_jump_source(pane)
                    .context("document has not loaded")?;
                let action = if references {
                    CommandAction::GotoReferences {
                        buffer_id: pane.buffer_id,
                        row,
                        column,
                    }
                } else {
                    CommandAction::GotoDefinition {
                        buffer_id: pane.buffer_id,
                        row,
                        column,
                    }
                };
                effects.push(Effect::DocumentJump {
                    source: self.jump_source(self.active_pane().context("no active pane")?),
                    action,
                });
            }
            "open" | "new"
                if let Some(pane) = self.active_pane()
                    && (host_view(state).is_none() || self.host_document.is_some()) =>
            {
                self.require_workspace()?;
                effects.push(Effect::OpenDocument {
                    view_id: pane.view_id,
                    path: (name == "open").then(|| arg.trim().to_owned()),
                });
            }
            "reload" => {
                let pane = doc.context("reload requires a file buffer")?;
                if !self.documents.is_reloading(pane.buffer_id) {
                    self.documents.queue_reload(pane.buffer_id)?;
                    effects.push(Effect::ReloadDocument {
                        buffer_id: pane.buffer_id,
                    });
                }
            }
            "write" if doc.is_some() => {
                let pane = doc.unwrap();
                if !self.documents.is_reloading(pane.buffer_id) {
                    let path = (!arg.is_empty()).then(|| arg.to_owned());
                    self.documents.save(pane.buffer_id, path, None)?;
                }
            }
            "vsplit" | "hsplit"
                if doc.is_some()
                    || page_focused
                    || self.active_manager().is_some()
                    || self.git_sidebar_focused()
                    || self.active_git_project() =>
            {
                self.require_workspace()?;
                let axis = if name == "vsplit" {
                    Axis::Vertical
                } else {
                    Axis::Horizontal
                };
                self.close_filter_prompt();
                ensure!(self.prompt.is_none(), "close the prompt before splitting");
                self.cancel_active_command(state);
                self.split_pane(axis, state)?;
            }
            "focus-next" | "focus-left" | "focus-right" | "focus-up" | "focus-down"
                if self.panes.is_some()
                    && (doc.is_some() || page_focused || self.active_manager().is_some()) =>
            {
                if self.fullscreen_pane().is_none()
                    && self.active_draft().is_none()
                    && self.prompt.is_none()
                {
                    self.focus_pane_by_command(name);
                }
            }
            "buffer" | "buffer-next" | "buffer-previous" if doc.is_some() => {
                self.require_workspace()?;
                let active = doc.unwrap();
                let buffers: Vec<_> = state
                    .buffers
                    .iter()
                    .filter_map(|buffer| {
                        (is_document(state, buffer.id)
                            && !self.is_discarding_scratch(state, buffer.id))
                        .then_some(buffer.id)
                    })
                    .collect();
                let buffer = match name {
                    "buffer" => arg.parse::<u64>().context("expected a buffer ID")?,
                    "buffer-next" => *buffers
                        .iter()
                        .find(|&&id| id > active.buffer_id)
                        .or_else(|| buffers.first())
                        .context("no document available")?,
                    _ => *buffers
                        .iter()
                        .rev()
                        .find(|&&id| id < active.buffer_id)
                        .or_else(|| buffers.last())
                        .context("no document available")?,
                };
                ensure!(
                    buffers.contains(&buffer),
                    "buffer {buffer} is not available"
                );
                let view = self.active_pane().context("no active pane")?.view_id;
                self.visit_document(view, buffer);
                self.panes.as_mut().unwrap().set_buffer(view, buffer);
                self.documents.open(buffer);
                self.pages.set_source_buffer(Some(buffer));
            }
            "document.keep-local" | "document.use-workspace" => {
                let keep_local = name == "document.keep-local";
                if !arg.is_empty() {
                    let buffer = arg.parse().context("expected a closed buffer ID")?;
                    effects.push(Effect::Notice(
                        self.documents.recover_closed(buffer, keep_local)?,
                    ));
                    return Ok(());
                }
                let pane = doc.context("no document is active")?;
                self.documents.resolve(pane.buffer_id, keep_local)?;
            }
            "exit" => {
                if let Some(notice) = self.review_exit_notice() {
                    anyhow::bail!("{notice}");
                }
                if let Some(notice) = self.leave_notice(state) {
                    anyhow::bail!("{notice}");
                }
                effects.push(Effect::Command(CommandAction::StopSession {
                    target: self.view_target(state)?,
                }));
            }
            "theme" if !arg.trim().is_empty() => {
                effects.push(Effect::Command(CommandAction::SetTheme {
                    target: self.view_target(state)?,
                    name: arg.trim().into(),
                }));
            }
            _ => {
                let target = if name == "theme" {
                    self.view_target(state)?
                } else {
                    self.target(state, None)?
                };
                effects.push(Effect::Command(CommandAction::Request {
                    target,
                    request: HostRequest::Action {
                        name: name.into(),
                        argument: payload(),
                    },
                }));
            }
        }
        Ok(())
    }

    fn goto_diagnostic(
        &mut self,
        direction: DiagnosticDirection,
        doc: Option<DocumentPane>,
        state: &SessionSnapshot,
    ) -> Result<()> {
        let current = doc.filter(|pane| {
            self.active_draft().is_none()
                && self.active_git_baseline().is_none()
                && !self.documents.is_reloading(pane.buffer_id)
                && self
                    .documents
                    .text(pane.buffer_id)
                    .is_some_and(|text| !text.readonly())
        });
        let diagnostics = current.and_then(|pane| {
            let version = self.documents.synchronized_version(pane.buffer_id)?;
            let diagnostics = state
                .buffers
                .iter()
                .find(|buffer| buffer.id == pane.buffer_id)?
                .diagnostics
                .as_ref()?;
            (diagnostics.version == version).then_some((pane, &diagnostics.ranges))
        });
        if let Some((pane, ranges)) = diagnostics {
            self.jump(|workbench| {
                workbench
                    .documents
                    .edit(pane.buffer_id, pane.view_id, |text| {
                        text.goto_diagnostic(pane.view_id, direction, ranges);
                        Ok(TextEffect::default())
                    })
            })?;
        } else {
            self.cancel_active_command(state);
        }
        Ok(())
    }

    fn focused_page_command(
        &mut self,
        name: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        if let Some(digit) = page_count_digit(name) {
            self.page_count.push(digit);
            return Ok(true);
        }
        let count = std::mem::take(&mut self.page_count).value().unwrap_or(1);
        if let Some(command) = TextCommand::parse(name) {
            let origin = self.begin_motion(command);
            if let Some(result) =
                self.pages
                    .text_command(command, count, self.documents.registers())
            {
                self.finish_text_input(
                    TextTarget::Preview(self.pages.subscription().unwrap()),
                    result?,
                    origin,
                    effects,
                );
                return Ok(true);
            }
        }
        if (matches!(name, "q" | "q!" | "quit" | "quit!")
            || name == "data.escape" && self.pages.escape_closes_page())
            && let Some(view) = self.active_pane()
            && self.close_page_layer(view.view_id, name.ends_with('!'), state, effects)?
        {
            return Ok(true);
        }
        if self.pages.history_jump_command(name) {
            return self.jump(|workbench| Ok(workbench.pages.command(name, count)));
        }
        Ok(self.pages.command(name, count))
    }

    fn close_page_layer(
        &mut self,
        view: u64,
        force: bool,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        self.capture_stacks();
        let Some(layer) = self
            .stack
            .layers
            .get(&view)
            .and_then(|layers| layers.last())
        else {
            return Ok(false);
        };
        if !matches!(
            layer.content,
            zess_protocol::workspace_view::LayerContent::Page(_)
        ) {
            return Ok(false);
        }
        self.remove_layers(&[layer.id], force, state, effects)?;
        Ok(true)
    }

    fn client_outline_source(&self, state: &SessionSnapshot) -> Option<u64> {
        if !self.pages.can_open_client_outline()
            || self.active_draft().is_some()
            || self.fullscreen_pane().is_some()
            || self.pages.scope().is_some()
        {
            return None;
        }
        let buffer = self.active_document(state)?.buffer_id;
        (is_document(state, buffer) && self.documents.text(buffer)?.has_outline()).then_some(buffer)
    }

    fn command(
        &mut self,
        call: zess_plugin::CommandInvocation,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let name = &call.name;
        let binding = self
            .editor
            .catalog()
            .and_then(|catalog| catalog.implementation(name))
            .cloned()
            .with_context(|| format!("unknown command: {name}"))?;
        if matches!(binding, BindingCommand::OpenOutline)
            && (self.git_sidebar_focused() || self.active_git_project())
        {
            return self.open_git_project_symbols(state);
        }
        if matches!(&binding, BindingCommand::BufferEvent {kind, event} if kind == OUTLINE && event == "open")
            && self.pages.has_multi_buffer_outline()
        {
            return self.open_git_project_symbol();
        }
        if matches!(binding, BindingCommand::OpenOutline)
            && let Some(buffer) = self.client_outline_source(state)
        {
            self.pages.set_source_buffer(Some(buffer));
            self.pages.open(OUTLINE, call.script_argument());
            self.pages.poll_outline(&mut self.documents);
            return Ok(());
        }
        self.pages.poll_outline(&mut self.documents);
        let native = match &binding {
            BindingCommand::Native => Some(name.as_str()),
            BindingCommand::Request(HostRequest::Action { name, .. }) => Some(name.as_str()),
            _ => None,
        };
        if self.git_sidebar_focused()
            && matches!(&binding, BindingCommand::BufferEvent { kind, event } if kind == "git-sidebar" && event == "stage")
            && self.git.as_mut().unwrap().pages.skip_staged_files()
        {
            return self.jump_git_project(state);
        }
        if self.focused_pages_mut().git_tree_command(name) {
            if self.git_sidebar_focused() {
                self.jump_git_project(state)?;
            }
            return Ok(());
        }
        let register = match native {
            Some(name) if name == "data.select-register" || page_count_digit(name).is_some() => {
                None
            }
            _ => self.focused_pages_mut().take_register(),
        };
        let mut invoke = |workbench: &mut Self, name: &str| {
            workbench.native_action(
                name,
                call.argument.as_deref(),
                || call.script_argument(),
                state,
                effects,
            )
        };
        match binding {
            BindingCommand::Native => invoke(self, name),
            BindingCommand::Request(HostRequest::Action { name, argument }) => {
                if argument.is_null() {
                    invoke(self, &name)
                } else {
                    self.native(&name, argument, state, effects)
                }
            }
            BindingCommand::Request(request) => {
                self.host_request(request, state, register, effects)
            }
            BindingCommand::BufferEvent {
                ref kind,
                ref event,
            } if self.pages.buffer_event(kind, event, 1) => Ok(()),
            BindingCommand::BufferEvent { .. }
            | BindingCommand::OpenOutline
            | BindingCommand::SelectedLines
            | BindingCommand::Script => {
                let mut argument = call.script_argument();
                if matches!(binding, BindingCommand::SelectedLines) {
                    argument["selected_lines"] = serde_json::to_value(self.selected_lines(state)?)?;
                }
                let mut target = self.target(state, register)?;
                if matches!(target, CommandTarget::Page { .. })
                    && let BindingCommand::BufferEvent { kind, event } = &binding
                {
                    if self.pages.prepare_files_command(&mut target, kind, event) {
                        return Ok(());
                    }
                    self.pages.allow_preview_focus(kind, event);
                }
                let effect = if matches!(
                    binding,
                    BindingCommand::Script | BindingCommand::SelectedLines
                ) {
                    self.script_invocation(state, target, call.name, argument)?
                } else {
                    Effect::Command(CommandAction::Invoke {
                        document: None,
                        target,
                        argument,
                        name: call.name,
                    })
                };
                effects.push(effect);
                Ok(())
            }
        }
    }

    fn apply_key(&mut self, key: &str, state: &SessionSnapshot, width: u16) -> Result<Vec<Effect>> {
        self.reconcile_filter_prompt();
        let mut effects = Vec::new();
        self.clipboard = None;
        if self.submitted_prompt.is_some() {
            return Ok(effects);
        }
        if self.page_confirmation().is_some() {
            if let Some(action) = self.editor.confirmation_keys().action(key) {
                let event = match action {
                    ConfirmationAction::Confirm => PromptEvent::Submit,
                    ConfirmationAction::Cancel => PromptEvent::Cancel,
                };
                self.notify_prompt(event, state, &mut effects);
            }
            return Ok(effects);
        }
        if let Some(prompt) = host::confirmation(state) {
            if let Some(action) = self.editor.confirmation_keys().action(key) {
                effects.push(host::answer_confirmation(prompt, action));
            }
            return Ok(effects);
        }
        let editor_focused = self.editor.help_focused() || self.editor.prompt_active();
        if !editor_focused
            && self.active_manager().is_some()
            && self
                .active_pane()
                .and_then(|pane| self.stack.manager_rows(pane.view_id))
                .is_some_and(|(manager, layers)| manager.feed_key(key, layers))
        {
            return Ok(effects);
        }
        if !editor_focused && self.stack_register_key(key) {
            return Ok(effects);
        }
        if !editor_focused && self.apply_pending_key(key, state, &mut effects)? {
            return Ok(effects);
        }
        let keys = self.key_context(state);
        let command_buffer_kind = self.command_buffer_kind(state).map(str::to_owned);
        let command_prompt_was_active = self.editor.command_prompt_active();
        let input = self.editor.handle_key(
            key,
            keys.context(command_buffer_kind.as_deref()),
            width,
            self.height,
        );
        let command_prompt_active = self.editor.command_prompt_active();
        if command_prompt_was_active
            && !command_prompt_active
            && !matches!(&input, Ok(ClientInput::Command(_)))
        {
            self.cancel_active_command(state);
        }
        match input? {
            ClientInput::Consumed
                if !editor_focused && self.editor.prompt_active() && !command_prompt_active =>
            {
                self.cancel_active_command(state);
            }
            ClientInput::CancelledKeySequence if !editor_focused => {
                self.cancel_active_command(state);
            }
            ClientInput::Consumed | ClientInput::CancelledKeySequence => {}
            ClientInput::Prompt(event) => self.notify_prompt(event, state, &mut effects),
            ClientInput::Command(call) => {
                self.command(call, state, &mut effects)?;
            }
            ClientInput::Unbound => {
                if self
                    .apply_unbound_key(key, keys.mode, state, &mut effects)?
                    .is_break()
                {
                    return Ok(effects);
                }
            }
        }
        if !editor_focused && (self.editor.prompt_active() || self.editor.help_focused()) {
            let help_focused = self.editor.help_focused();
            let pages = self.focused_pages_mut();
            if help_focused {
                pages.take_register();
            }
            pages.focus_changed();
        }
        self.page_effects(state, &mut effects)?;
        Ok(effects)
    }

    fn apply_pending_key(
        &mut self,
        key: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<bool> {
        if self.active_draft().is_some() {
            return self.layer_pending(key, effects);
        }
        if let Some((text, pane)) = self.active_git_baseline() {
            if text.has_pending_input(BASELINE_VIEW) {
                let origin = self.begin_navigation(text.awaiting_word_target(BASELINE_VIEW));
                let (text, _) = self.active_git_baseline_mut().unwrap();
                let effect = text.input_text(BASELINE_VIEW, key)?;
                self.finish_text_input(TextTarget::GitBaseline(pane), effect, origin, effects);
                return Ok(true);
            }
        } else if let Some(pane) = self.active_document(state)
            && let Some(text) = self.documents.text(pane.buffer_id)
            && text.has_pending_input(pane.view_id)
        {
            let origin = self.begin_navigation(text.awaiting_word_target(pane.view_id));
            let effect = self.documents.input(pane.buffer_id, pane.view_id, key)?;
            self.finish_text_input(pane.into(), effect, origin, effects);
            return Ok(true);
        }
        if let Some((text, id)) = self.pages.preview_text()
            && text.has_pending_input(id)
        {
            let awaiting_word = text.awaiting_word_target(id);
            let navigation = self.begin_navigation(awaiting_word);
            let Some(effect) = self.pages.text_input(key) else {
                return Ok(false);
            };
            self.finish_text_input(
                TextTarget::Preview(self.pages.subscription().unwrap()),
                effect?,
                navigation,
                effects,
            );
            return Ok(true);
        }
        let sidebar_focused = self.git_sidebar_focused();
        let pages = self.focused_pages_mut();
        let previous = sidebar_focused
            .then(|| pages.primary_item().map(str::to_owned))
            .flatten();
        if pages.feed_key(key) {
            if sidebar_focused && previous.as_deref() != pages.primary_item() {
                self.jump_git_project(state)?;
            }
            self.page_effects(state, effects)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn apply_unbound_key(
        &mut self,
        key: &str,
        mode: ModeId,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<ControlFlow<()>> {
        if self.layer_input(key, effects)? {
            return Ok(ControlFlow::Break(()));
        }
        if let Some((text, _)) = self.active_git_baseline_mut() {
            if let Some(digit) = key.parse::<u8>().ok().filter(|n| *n < 10) {
                text.push_command_count(BASELINE_VIEW, digit);
            } else {
                text.cancel_pending_command(BASELINE_VIEW);
            }
        } else if let Some(pane) = self.active_document(state) {
            if self.documents.is_reloading(pane.buffer_id) {
                return Ok(ControlFlow::Break(()));
            }
            if matches!(mode, ModeId::NORMAL | ModeId::SELECT)
                && let Some(digit) = key.parse::<u8>().ok().filter(|n| *n < 10)
            {
                self.apply_file_edit(pane, FileEdit::Count(digit), effects)?;
            } else if mode == ModeId::INSERT {
                let effect = self.documents.input(pane.buffer_id, pane.view_id, key)?;
                self.text_effect(pane, effect, effects);
            } else {
                self.cancel_active_command(state);
            }
        } else if mode == ModeId::INSERT
            && let Some(effect) = self.pages.text_input(key)
        {
            self.text_effect(
                TextTarget::Preview(self.pages.subscription().unwrap()),
                effect?,
                effects,
            );
        } else if state.prompt.is_some() && key.chars().count() == 1 {
            self.native("prompt.insert-text", json!({"text":key}), state, effects)?;
        } else if self.uses_page_count()
            && let Ok(digit) = key.parse::<u8>()
            && digit < 10
        {
            self.page_count.push(digit);
        }
        Ok(ControlFlow::Continue(()))
    }

    fn apply_paste(&mut self, text: String, state: &SessionSnapshot) -> Result<Vec<Effect>> {
        let mut effects = Vec::new();
        self.clipboard = None;
        if self.submitted_prompt.is_some() || self.confirmation_active(state) {
            return Ok(effects);
        }
        if self.editor.paste(&text) {
            if self.editor.external_prompt() {
                self.notify_prompt(PromptEvent::Changed, state, &mut effects);
            }
        } else if self.layer_paste(&text, &mut effects)? {
            return Ok(effects);
        } else if self.git_project_selection_mode().is_some() {
            anyhow::bail!(
                "paste is unavailable with this Project Diff selection; press Escape to clear it"
            );
        } else if let Some((baseline, pane)) = self.active_git_baseline_mut() {
            let effect = baseline.paste_text(BASELINE_VIEW, &text)?;
            self.text_effect(TextTarget::GitBaseline(pane), effect, &mut effects);
        } else if let Some(pane) = self.active_document(state) {
            self.apply_file_edit(pane, FileEdit::Paste(text), &mut effects)?;
        } else if let Some(result) = self.pages.paste(&text) {
            self.text_effect(
                TextTarget::Preview(self.pages.subscription().unwrap()),
                result?,
                &mut effects,
            );
        } else if state.prompt.is_some() {
            self.native(
                "prompt.insert-text",
                json!({"text":text}),
                state,
                &mut effects,
            )?;
        }
        self.page_effects(state, &mut effects)?;
        Ok(effects)
    }

    fn click_command(
        &mut self,
        name: &str,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        let keys = self.key_context(state);
        let command = self
            .editor
            .catalog()
            .and_then(|catalog| catalog.commands.resolve(name))
            .with_context(|| format!("unknown command: {name}"))?;
        command.require_available(
            zess_plugin::CommandContext {
                scopes: &keys.scopes,
                buffer_kind: self.command_buffer_kind(state),
                ..Default::default()
            },
            name,
        )?;
        let id = command.id.clone();
        self.command(
            zess_plugin::CommandInvocation {
                name: id,
                argument: None,
            },
            state,
            effects,
        )
    }

    fn apply_mouse(
        &mut self,
        event: &MouseEvent,
        state: &SessionSnapshot,
        width: u16,
        height: u16,
    ) -> Result<Vec<Effect>> {
        let mut effects = Vec::new();
        self.clipboard = None;
        if self.submitted_prompt.is_some() || self.confirmation_active(state) {
            return Ok(effects);
        }
        if self.editor.picker_active() {
            if let Some(event) =
                self.editor
                    .picker_mouse(event, width, height, state.editor_options.scroll_lines)
            {
                self.notify_prompt(event, state, &mut effects);
            }
            return Ok(effects);
        }
        if !self.editor.mouse(event, width, height)
            && !self.layer_mouse(event, state.editor_options.scroll_lines)
        {
            let hit = self.git_mouse(event, state.editor_options.scroll_lines, state)?;
            let hit = if hit.is_some() {
                hit
            } else {
                self.page_mouse(event, state)?
            };
            if let Some(hit) = hit {
                if matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick) {
                    self.page_count.clear();
                }
                if let PageMouseHit::Command(name) = hit {
                    self.click_command(&name, state, &mut effects)?;
                }
            } else {
                self.mouse_text(event, state, &mut effects)?;
            }
        }
        self.page_effects(state, &mut effects)?;
        Ok(effects)
    }
}
