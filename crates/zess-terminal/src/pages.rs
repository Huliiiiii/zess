use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashSet},
    ops::Range,
    rc::Rc,
    time::Instant,
};

use serde_json::{Value, json};
use zess_git::{DiffSide, IndexSnapshot};
use zess_plugin::{
    BindingCatalog, HostRequest, IdentityRegistry, ItemFilterDomain, ItemNavigation, ItemSelection,
    ItemSourceRevision, KeyScopeId, ModeId, Navigation, PageCachePolicy, PageNavigationSource,
    StatusConfig,
};
use zess_protocol::{
    ClientMessage, CommandAction, CommandTarget,
    resource::{
        FilterKind, GitComparisonOutcome, PageCacheEntry, PageCacheKey, PageCommandInput,
        PageDocument, PageFilter, PageId, PageInput, PageSource, PageSplit,
        ResourceCacheInvalidation, ResourceEvent, ResourceRequest, ResourceUpdate,
        ResourceUpdateKind,
    },
    workspace_view::{
        DocumentPane,
        pages::{PagePosition, PageTabPosition, PageWorkspace},
    },
};
use zess_text::TextPromptKind;
use zess_ui::{Display, Frame, MouseEvent, MouseKind, RowColumns};

use crate::{documents::Documents, statusline::Statuslines};

mod cache;
mod files;
mod filter;
mod git;
pub(crate) mod live_diff;
mod multi_buffer;
mod outline;
mod presentation;
mod project_symbols;
mod publication;
mod render_cache;
mod subscription;
#[cfg(test)]
mod tests;
mod workspace_search;
use files::{DirectoryCache, FileRows, FileRowsUpdate, LocalFiles};
pub(crate) use filter::ItemAnchors;
use filter::PageFilterEdit;
use git::{GitFiles, GitWorktree, WorktreePublication};
pub(crate) use git::{GitWorktreeChange, GitWorktreeChanges, StageWorktreePublication};
pub(crate) use multi_buffer::SymbolSelection;
use outline::{ClientOutline, OutlineBackend};
pub(crate) use presentation::item_rows;
use presentation::{PreviewSource, Previews};
use project_symbols::ProjectDocuments;
use render_cache::RenderCache;
use subscription::PageSubscription;
use workspace_search::WorkspaceSearch;

struct PageIdentity {
    view_id: u64,
    buffer_id: u64,
}

enum PreviewFocus {
    Automatic,
    Local(u64),
    Requested(u64),
}

#[expect(
    clippy::large_enum_variant,
    reason = "Each page owns one row model and keeps the Git projection inline for filtering and rendering."
)]
enum PageRows {
    Plugin(FileRows),
    WorkspaceFiles(Box<LocalFiles>),
    Git(GitFiles),
    ClientOutline(Box<ClientOutline>),
    ServerOutline,
    WorkspaceSearch(WorkspaceSearch),
    LocalItems,
}

impl Default for PageRows {
    fn default() -> Self {
        Self::Plugin(FileRows::default())
    }
}

impl PageRows {
    fn split(&self) -> Self {
        match self {
            Self::WorkspaceSearch(search) => Self::WorkspaceSearch(search.clone()),
            Self::ClientOutline(outline) => Self::ClientOutline(outline.clone()),
            Self::ServerOutline => Self::ServerOutline,
            Self::LocalItems => Self::LocalItems,
            _ => Self::default(),
        }
    }
}

#[derive(Default)]
struct RegisterSelection {
    choosing: bool,
    selected: Option<char>,
}

impl RegisterSelection {
    const fn begin(&mut self) {
        self.choosing = true;
    }

    fn feed_key(&mut self, key: &str) -> bool {
        if !self.choosing {
            return false;
        }
        self.choosing = false;
        let mut chars = key.chars();
        self.selected = chars.next().filter(|_| chars.next().is_none());
        true
    }

    const fn is_choosing(&self) -> bool {
        self.choosing
    }

    const fn selected(&self) -> Option<char> {
        self.selected
    }

    const fn take(&mut self) -> Option<char> {
        self.selected.take()
    }

    const fn cancel(&mut self) -> bool {
        self.choosing = false;
        self.selected.take().is_some()
    }
}

struct Page {
    position: PagePosition<ModeId>,
    transport: Rc<PageTransport>,
    display: Display,
    item_filter_domain: ItemFilterDomain,
    cache_policy: PageCachePolicy,
    rows: PageRows,
    columns: RowColumns,
    item_count: usize,
    identity: Option<PageIdentity>,
    options: Value,
    previews: Previews,
    live_diff: Option<live_diff::Editor>,
    live_diff_request: Option<(String, Option<u64>)>,
    preview_primary: Option<String>,
    visible_preview: Option<PageCacheEntry>,
    visible_rows: Option<PageCacheEntry>,
    subscription: Option<PageSubscription>,
    filter_edit: Option<PageFilterEdit>,
    pending_filter_anchors: Option<ItemAnchors>,
    preview_focus: PreviewFocus,
    document_scoped: bool,
    jump: Option<zess_ui::ItemJump>,
    register: RegisterSelection,
    dragging: bool,
}

impl Page {
    fn new(
        page_id: PageId,
        source: PageSource,
        source_buffer: Option<u64>,
        transport: Rc<PageTransport>,
    ) -> Self {
        let display = Display {
            title: match source.kind.as_str() {
                "files" => "Files".into(),
                "git" | "git-sidebar" | "git-history" | "git-commit-files" => "Git".into(),
                other => other.to_owned(),
            },
            ..Default::default()
        };
        Self {
            position: PagePosition {
                page_id,
                clone_from: None,
                source,
                source_buffer,
                selection: ItemSelection::default(),
                scroll: 0,
                horizontal_scroll: 0,
                mode: ModeId::NORMAL,
                filter: None,
                files_expanded: None,
                preview: None,
            },
            transport,
            display,
            item_filter_domain: ItemFilterDomain::default(),
            cache_policy: PageCachePolicy::default(),
            rows: PageRows::default(),
            columns: RowColumns::default(),
            item_count: 0,
            identity: None,
            options: json!({}),
            previews: Previews::default(),
            live_diff: None,
            live_diff_request: None,
            preview_primary: None,
            visible_preview: None,
            visible_rows: None,
            subscription: None,
            filter_edit: None,
            pending_filter_anchors: None,
            preview_focus: PreviewFocus::Automatic,
            document_scoped: true,
            jump: None,
            register: RegisterSelection::default(),
            dragging: false,
        }
    }

    const fn ready(&self) -> bool {
        matches!(self.rows, PageRows::LocalItems)
            || self.subscription.is_some()
            || self.has_local_outline()
    }

    fn live_diff_visible(&self) -> bool {
        self.live_diff.as_ref().is_some_and(|editor| {
            !editor.fallback && self.position.selection.primary.as_ref() == Some(&editor.primary)
        }) && self.previews.has_live_diff_slot()
            && !self.previews.retains_stale_content()
    }

    fn preview_pending(&mut self) {
        if let Some(subscription) = &mut self.subscription {
            subscription.patch_revision = None;
        }
        self.previews.pending();
    }

    fn is_git(&self) -> bool {
        matches!(
            self.position.source.kind.as_str(),
            "git" | "git-history" | "git-commit-files"
        )
    }

    fn preview_selection_pending(&mut self) {
        self.preview_pending();
        if self.is_git() {
            let same_item = self.preview_primary == self.position.selection.primary;
            self.previews.await_selection(same_item, Instant::now());
        }
    }

    fn own_preview(&mut self) {
        if self.is_git() {
            self.preview_primary
                .clone_from(&self.position.selection.primary);
        }
    }

    fn preview_key(&self, width: u16, height: u16) -> Option<PageCacheKey> {
        Some(PageCacheKey::Preview {
            primary: self.position.selection.primary.clone()?,
            width: usize::from(width) / 2,
            height: usize::from(height.saturating_sub(1)),
        })
    }

    fn has_selected_preview(&self, width: u16, height: u16) -> bool {
        self.visible_preview
            .as_ref()
            .is_some_and(|entry| self.preview_key(width, height).as_ref() == Some(&entry.key))
    }

    fn forget_cached_projections(&mut self, cache: &mut RenderCache) {
        cache.forget_page(self.position.page_id);
        self.visible_preview = None;
        self.visible_rows = None;
    }

    fn invalidate_visible_projections(
        &mut self,
        entries: &[PageCacheEntry],
        reason: ResourceCacheInvalidation,
    ) {
        if self
            .visible_preview
            .as_ref()
            .is_some_and(|entry| entries.contains(entry))
        {
            self.visible_preview = None;
            if reason == ResourceCacheInvalidation::Changed {
                self.preview_pending();
            }
        }
        if self
            .visible_rows
            .as_ref()
            .is_some_and(|entry| entries.contains(entry))
        {
            self.visible_rows = None;
        }
    }

    const fn can_focus_preview(&self, generation: u64) -> bool {
        !matches!(self.preview_focus, PreviewFocus::Local(current) if current == generation)
    }

    fn filter_pending(&self) -> bool {
        self.subscription
            .as_ref()
            .is_some_and(|subscription| subscription.filter_pending)
    }

    fn item_rows(&self, height: u16) -> Range<usize> {
        let status = self.options.get("statusline").and_then(Value::as_str) != Some("");
        let end = usize::from(height.saturating_sub(1)).saturating_sub(usize::from(status));
        let header = end > 0
            && (!self.display.tabs.is_empty()
                || !self.display.header.is_empty()
                || (!status && self.filter_pending()));
        usize::from(header)..end
    }

    fn begin_jump(&mut self, frame_height: u16) {
        self.jump = zess_ui::ItemJump::new(
            self.display
                .rows
                .iter()
                .skip(self.position.scroll)
                .take(self.item_rows(frame_height).len())
                .map(|row| row.id.as_str()),
        );
    }

    fn choose(&mut self, row: usize, extend: bool, height: usize) -> bool {
        let Some(target) = self.display.rows.get(row).filter(|row| !row.id.is_empty()) else {
            return false;
        };
        let selection = &mut self.position.selection;
        if extend || self.position.mode == ModeId::SELECT {
            let anchor = self
                .display
                .rows
                .iter()
                .position(|row| Some(&row.id) == selection.anchor.as_ref())
                .unwrap_or(row);
            selection.selected = self.display.rows[anchor.min(row)..=anchor.max(row)]
                .iter()
                .filter(|row| !row.id.is_empty())
                .map(|row| row.id.clone())
                .collect();
        } else {
            selection.selected = vec![target.id.clone()];
            selection.anchor = Some(target.id.clone());
        }
        selection.primary = Some(target.id.clone());
        self.position.scroll = zess_ui::scroll_with_margin(self.position.scroll, row, height, 5);
        true
    }

    fn measure_display(&mut self) {
        self.columns = RowColumns::measure(&self.display.rows, self.display.column_alignment);
        self.item_count = self
            .display
            .rows
            .iter()
            .map(|row| row.id.as_str())
            .filter(|id| !id.is_empty())
            .collect::<HashSet<_>>()
            .len();
    }

    fn modified(&self) -> bool {
        self.transport
            .modified_models
            .borrow()
            .contains(&self.position.model_id())
    }

    fn snapshot(&self) -> PagePosition {
        let mut position = self.position.clone();
        if let Some(documents) = self.multi_buffer() {
            position.source.argument = json!({"project_symbols": documents.buffer.documents()});
        }
        position.files_expanded = self.files_expansion();
        position.preview = self.previews.snapshot().or(position.preview);
        self.save_filter_position(&mut position);
        position.map_mode(|mode| self.transport.identities.mode_name(mode).to_string())
    }

    fn restore(position: PagePosition, workspace: &str, transport: &Rc<PageTransport>) -> Self {
        let mut page = Self::new(
            position.page_id,
            position.source.clone(),
            position.source_buffer,
            transport.clone(),
        );
        page.position = position.map_mode(|name| transport.identities.intern_mode(&name));
        page.restore_project_symbols();
        page.previews.set_root(workspace);
        page
    }
}

#[derive(Default)]
struct PageTransport {
    identities: IdentityRegistry,
    outline_backend: RefCell<OutlineBackend>,
    context_epoch: Cell<u64>,
    modified_models: RefCell<HashSet<PageId>>,
    page_watermarks: RefCell<BTreeMap<u64, u64>>,
    subscription: Cell<u64>,
    diff_view: Cell<u64>,
    requests: RefCell<Vec<ClientMessage>>,
    file_cache: RefCell<DirectoryCache>,
    render_cache: RefCell<RenderCache>,
    git_worktree: RefCell<GitWorktree>,
    announced_cache: RefCell<Option<HashSet<PageCacheEntry>>>,
}

impl PageTransport {
    fn cancel_project_symbols(&self, id: u64) {
        self.requests.borrow_mut().retain(|message| {
            !matches!(
                message,
                ClientMessage::Resource {
                    request: ResourceRequest::ProjectSymbols { subscription_id, .. },
                } if *subscription_id == id
            )
        });
    }

    fn allocate_page(&self) -> PageId {
        let context_epoch = self.context_epoch.get();
        let mut watermarks = self.page_watermarks.borrow_mut();
        let sequence = watermarks.entry(context_epoch).or_default();
        *sequence += 1;
        PageId {
            context_epoch,
            sequence: *sequence,
        }
    }
}

#[derive(Default)]
pub(crate) struct PagePublication {
    pub(crate) requests: Vec<HostRequest>,
    pub(crate) document: Option<PageDocument>,
    pub(crate) git_comparison: Option<GitComparisonOutcome>,
    pub(crate) git_worktree_changes: GitWorktreeChanges,
}

pub(crate) enum PageMouseHit {
    Handled,
    Command(String),
}

fn allocate_id(counter: &Cell<u64>) -> u64 {
    let next = counter.get() + 1;
    counter.set(next);
    next
}

#[derive(Default)]
pub(crate) struct Pages {
    stack: Vec<Page>,
    suspended: bool,
    cached: Vec<Page>,
    inactive_tabs: BTreeMap<(Option<PageId>, String, String), Vec<Page>>,
    transport: Rc<PageTransport>,
    effects: Vec<HostRequest>,
    actions: Vec<CommandAction>,
    last_search: String,
    width: u16,
    height: u16,
    inactive: bool,
    source_buffer: Option<u64>,
    workspace: String,
}

impl Pages {
    fn request_live_diff(&mut self, explicit: bool) -> bool {
        let Some(page) = self.stack.last_mut().filter(|page| {
            page.position.source.kind.as_str() == "git" && page.subscription.is_some()
        }) else {
            return false;
        };
        if explicit
            && page
                .previews
                .focused_slot()
                .is_some_and(|slot| slot != DiffSide::Unstaged.as_str())
        {
            return false;
        }
        let Some((path, line, external)) = page.previews.live_diff_candidate() else {
            return false;
        };
        let path = path.to_owned();
        if page
            .position
            .selection
            .primary
            .as_deref()
            .is_none_or(|id| id.strip_prefix("file:") != Some(path.as_str()))
        {
            return false;
        }
        if explicit {
            let before = page.previews.focused_slot().map(str::to_owned);
            page.previews.focus_live_diff();
            if let Some(editor) = &mut page.live_diff
                && Some(&editor.primary) == page.position.selection.primary.as_ref()
                && !editor.awaiting_baseline
            {
                editor.fallback = false;
                if page.previews.focused_slot() != before.as_deref() {
                    self.focus_changed();
                }
                return true;
            }
        } else if external && !page.live_diff_visible() {
            return false;
        }
        let identity = (
            path,
            page.subscription
                .as_ref()
                .and_then(|sub| sub.patch_revision),
        );
        if !explicit && page.live_diff_request.as_ref() == Some(&identity) {
            return false;
        }
        let path = identity.0.clone();
        page.live_diff_request = Some(identity);
        self.update(ResourceEvent::OpenLiveDiff { path, line });
        true
    }

    #[expect(
        clippy::similar_names,
        reason = "page owns the document pane being bound"
    )]
    pub(crate) fn bind_live_diff(
        &mut self,
        buffer_id: u64,
        baseline: IndexSnapshot,
        comparison_lines: Option<live_diff::ComparisonLines>,
    ) -> Option<(DocumentPane, bool)> {
        let page = self.stack.last_mut()?;
        let primary = page.position.selection.primary.clone()?;
        if let Some(editor) = &mut page.live_diff
            && editor.primary == primary
            && editor.pane.buffer_id == buffer_id
        {
            editor.set_baseline(baseline);
            if let Some(lines) = comparison_lines {
                editor.share_comparison_lines(lines);
            }
            return Some((editor.pane, false));
        }
        let pane = DocumentPane {
            buffer_id,
            view_id: page.live_diff.as_ref().map_or_else(
                || u64::MAX - allocate_id(&self.transport.diff_view),
                |editor| editor.pane.view_id,
            ),
        };
        let mut editor = live_diff::Editor::new(pane, primary, baseline);
        if let Some(lines) = comparison_lines {
            editor.share_comparison_lines(lines);
        }
        page.live_diff = Some(editor);
        Some((pane, true))
    }

    pub(crate) fn live_document(&self) -> Option<DocumentPane> {
        let page = self.stack.last()?;
        (page.subscription.is_some()
            && page.live_diff_visible()
            && page.previews.focused_slot() == Some(DiffSide::Unstaged.as_str()))
        .then(|| page.live_diff.as_ref().unwrap().pane)
    }

    pub(crate) fn advance_live_diff(&mut self, documents: &mut Documents) {
        if let Some(editor) = self
            .stack
            .last_mut()
            .and_then(|page| page.live_diff.as_mut())
        {
            editor.advance_patch(documents, DiffSide::Unstaged);
        }
    }

    pub(crate) fn poll_live_diff(&mut self, documents: &Documents) -> bool {
        let Some(page) = self
            .stack
            .last_mut()
            .filter(|page| page.live_diff_visible())
        else {
            return false;
        };
        page.live_diff.as_mut().unwrap().poll_comparison(documents)
    }

    pub(crate) fn update_live_diff(
        &mut self,
        buffer: u64,
        baseline: Option<&IndexSnapshot>,
        comparison_lines: Option<&live_diff::ComparisonLines>,
    ) {
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        if let Some(editor) = &mut page.live_diff
            && editor.pane.buffer_id == buffer
        {
            if let Some(baseline) = baseline {
                editor.set_baseline(baseline.clone());
                if let Some(lines) = comparison_lines {
                    editor.share_comparison_lines(lines.clone());
                }
            } else {
                editor.invalidate_baseline();
                page.live_diff_request = None;
                if !page.live_diff_visible() {
                    return;
                }
                // Retry after the index changed outside this editor.
                self.request_live_diff(false);
            }
        }
    }

    pub(crate) fn live_editor(&self) -> Option<&live_diff::Editor> {
        self.live_document()?;
        self.stack.last()?.live_diff.as_ref()
    }

    pub(crate) fn can_toggle_diff_text(&self) -> bool {
        self.stack
            .last()
            .is_some_and(|page| page.previews.can_toggle_diff_text())
    }

    pub(crate) fn preview_patch_scope(&self) -> Option<&'static str> {
        let page = self.stack.last()?;
        page.subscription.as_ref()?.patch_revision?;
        page.previews.patch_scope()
    }

    pub(crate) fn advance_patch_selection(&mut self, side: DiffSide) {
        if let Some(page) = self.stack.last_mut() {
            page.previews.advance_patch_selection(side);
        }
    }

    #[expect(
        clippy::similar_names,
        reason = "page owns the active document pane used to resolve the command target"
    )]
    pub(crate) fn live_diff_command(
        &mut self,
        name: &str,
        documents: &mut Documents,
    ) -> anyhow::Result<bool> {
        let Some(pane) = self.live_document() else {
            return Ok(false);
        };
        let page = self.stack.last_mut().unwrap();
        let editor = page.live_diff.as_mut().unwrap();
        match name {
            "diff.apply-selection" => editor.stage(documents)?,
            "git-diff.stage-hunk" => editor.stage_hunk(documents)?,
            "git-diff.restore-hunk" => editor.restore_hunk(documents)?,
            name if let Some(motion) = zess_plugin::HunkMotion::parse(name) => {
                editor.move_hunk(motion, documents)?;
            }
            "diff.toggle-text"
                if page
                    .previews
                    .live_diff_candidate()
                    .is_some_and(|(_, _, external)| external) =>
            {
                editor.fallback = true;
            }
            "preview.open-source" => {
                let path = editor.primary.strip_prefix("file:").unwrap().to_owned();
                let line = documents
                    .position(pane.buffer_id, pane.view_id)
                    .unwrap_or_default()
                    .0;
                self.update(ResourceEvent::OpenSource {
                    path,
                    line,
                    fullscreen: false,
                });
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(crate) fn mouse_live_diff(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
        documents: &mut Documents,
    ) -> anyhow::Result<bool> {
        let Some(page) = self
            .stack
            .last_mut()
            .filter(|page| page.live_diff_visible())
        else {
            return Ok(false);
        };
        let editor = page.live_diff.as_mut().unwrap();
        let worktree = editor.mouse(event, scroll_lines, documents)?;
        let index = editor.index_hit(event);
        if !worktree && !index {
            return Ok(false);
        }
        if matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick) {
            let before = page.previews.focused_slot().map(str::to_owned);
            if worktree {
                page.previews.focus_live_diff();
            } else {
                page.previews.leave();
            }
            page.dragging = false;
            page.jump = None;
            let register_cleared = page.register.cancel();
            if page.previews.focused_slot() != before.as_deref() {
                self.focus_changed();
            }
            if register_cleared {
                self.update(ResourceEvent::Register);
            }
        }
        Ok(true)
    }

    pub(crate) fn local_items(kind: &str, title: &str, open_command: &str) -> Self {
        let mut pages = Self::default();
        let mut page = Page::new(
            pages.transport.allocate_page(),
            PageSource {
                kind: kind.into(),
                argument: Value::Null,
            },
            None,
            pages.transport.clone(),
        );
        page.rows = PageRows::LocalItems;
        page.display.title = title.into();
        page.options = json!({"double-click-command": open_command});
        pages.stack.push(page);
        pages
    }

    pub(crate) fn primary_item(&self) -> Option<&str> {
        self.stack.last()?.position.selection.primary.as_deref()
    }

    pub(crate) fn git_sidebar_position(
        &self,
    ) -> Option<zess_protocol::workspace_view::SidebarPosition> {
        let position = &self.stack.last()?.position;
        position.selection.primary.as_ref()?;
        Some(zess_protocol::workspace_view::SidebarPosition {
            selection: position.selection.clone(),
            scroll: position.scroll,
        })
    }

    pub(crate) fn restore_git_sidebar_position(
        &mut self,
        position: &zess_protocol::workspace_view::SidebarPosition,
    ) {
        if let Some(page) = self.stack.last_mut() {
            page.position.selection.clone_from(&position.selection);
            page.position.scroll = position.scroll;
        }
    }

    pub(crate) fn git_sidebar_directory_selected(&self) -> bool {
        self.primary_item()
            .is_some_and(|id| id.starts_with("directory:"))
    }

    pub(crate) fn select_git_sidebar_item(&mut self, id: &str) {
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        if page.position.selection.primary.as_deref() == Some(id) {
            return;
        }
        if page.has_local_git_files() && !page.reveal_git_file(id, self.height) {
            return;
        }
        if let Some(row) = page.display.rows.iter().position(|row| row.id == id) {
            let height = page.item_rows(self.height).len();
            page.position.scroll =
                zess_ui::scroll_with_margin(page.position.scroll, row, height, 5);
        }
        page.position.selection = ItemSelection {
            primary: Some(id.into()),
            selected: vec![id.into()],
            anchor: Some(id.into()),
        };
        self.update(ResourceEvent::Select {
            navigation: ItemNavigation::Step,
        });
    }

    pub(crate) fn label_width(&self) -> usize {
        self.stack.last().map_or(0, |page| match &page.rows {
            PageRows::Git(files) => files.label_width,
            _ => page.columns.label_width(),
        })
    }

    pub(crate) fn publish_local_items(
        &mut self,
        rows: Vec<zess_ui::DisplayRow>,
        preferred: Option<&str>,
    ) {
        let page = self.stack.last_mut().unwrap();
        let selection = &mut page.position.selection;
        let previously_selected_row = page
            .display
            .rows
            .iter()
            .position(|row| Some(&row.id) == selection.primary.as_ref());
        let find = |id: &str| rows.iter().position(|row| row.id == id);
        let selected_row = preferred
            .and_then(find)
            .or_else(|| selection.primary.as_deref().and_then(find))
            .or_else(|| {
                (!rows.is_empty()).then(|| previously_selected_row.unwrap_or(0).min(rows.len() - 1))
            });
        let primary = selected_row.map(|index| rows[index].id.clone());
        let moved = selection.primary != primary;
        page.display.rows = rows;
        if moved {
            page.position.selection = ItemSelection {
                selected: primary.iter().cloned().collect(),
                anchor: primary.clone(),
                primary,
            };
        } else {
            selection
                .selected
                .retain(|id| page.display.rows.iter().any(|row| &row.id == id));
            if selection
                .anchor
                .as_ref()
                .is_some_and(|id| !selection.selected.contains(id))
            {
                selection.anchor.clone_from(&selection.primary);
            }
        }
        let height = page.item_rows(self.height).len();
        page.position.scroll = selected_row.map_or(0, |index| {
            zess_ui::scroll_with_margin(page.position.scroll, index, height, 5)
        });
        page.jump = None;
        page.measure_display();
    }

    pub(crate) fn identities(&self) -> &IdentityRegistry {
        &self.transport.identities
    }

    pub(crate) fn sibling(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            width: self.width,
            height: self.height,
            source_buffer: self.source_buffer,
            workspace: self.workspace.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn attach(
        &self,
        context_epoch: u64,
        server: &zess_protocol::ServerInstanceId,
    ) -> u64 {
        self.transport.git_worktree.borrow_mut().attach(server);
        self.transport.context_epoch.replace(context_epoch)
    }

    pub(crate) fn page_watermarks(&self) -> Vec<PageId> {
        self.transport
            .page_watermarks
            .borrow()
            .iter()
            .map(|(&context_epoch, &sequence)| PageId {
                context_epoch,
                sequence,
            })
            .collect()
    }

    pub(crate) fn restore_page_watermarks(&self, saved: &[PageId]) {
        *self.transport.page_watermarks.borrow_mut() = saved
            .iter()
            .map(|id| (id.context_epoch, id.sequence))
            .collect();
    }

    pub(crate) const fn set_source_buffer(&mut self, id: Option<u64>) {
        self.source_buffer = id;
    }

    pub(crate) fn set_workspace(&mut self, workspace: String) {
        if self.workspace == workspace {
            return;
        }
        self.workspace = workspace;
        self.transport
            .git_worktree
            .borrow_mut()
            .set_workspace(&self.workspace);
        self.clear_cache();
        for page in self
            .stack
            .iter_mut()
            .chain(&mut self.cached)
            .chain(self.inactive_tabs.values_mut().flatten())
        {
            if matches!(page.rows, PageRows::Git(_)) {
                page.rows = PageRows::default();
            }
            page.invalidate_workspace_search();
            page.visible_preview = None;
            page.visible_rows = None;
            page.previews.set_root(&self.workspace);
        }
    }

    pub(crate) fn event_slot(&self) -> Option<&str> {
        self.stack.last()?.previews.interaction_slot()
    }

    pub(crate) fn diff_search_kind(&self) -> Option<TextPromptKind> {
        self.stack.last()?.previews.diff_search_kind()
    }

    pub(crate) fn event_selection(&self) -> Option<zess_protocol::editor_events::EditorSelection> {
        let page = self.stack.last()?;
        Some(page.previews.event_selection().unwrap_or_else(|| {
            zess_protocol::editor_events::EditorSelection::Items {
                selection: page.verified_file_selection().clone(),
            }
        }))
    }

    pub(crate) fn subscription(&self) -> Option<u64> {
        self.stack.last()?.subscription_id()
    }

    pub(crate) fn command_target(&self, register: Option<char>) -> Option<CommandTarget> {
        self.stack.last()?.command_target(register)
    }

    pub(crate) fn command_buffer_kind(&self) -> Option<&str> {
        let page = self.stack.last()?;
        if page.subscription.is_none() && !page.has_local_outline() {
            return None;
        }
        Some(page.position.source.kind.as_str())
    }

    pub(crate) fn verifying_file_rows(&self) -> bool {
        self.stack.last().is_some_and(Page::verifying_file_rows)
    }

    pub(crate) fn prepare_files_command(
        &mut self,
        target: &mut CommandTarget,
        kind: &str,
        event: &str,
    ) -> bool {
        let CommandTarget::Page {
            subscription_id,
            input,
        } = target
        else {
            return false;
        };
        let Some(page) = self.stack.last_mut().filter(|page| {
            page.subscription_id() == Some(*subscription_id)
                && page.position.source.kind.as_str() == kind
                && page.previews.scope().is_none()
        }) else {
            return false;
        };
        if page.has_local_file_rows() {
            return self.navigate_local_file_rows(event);
        }
        if page.navigate_file_rows(event, &mut self.transport.file_cache.borrow_mut()) {
            input.generation = page
                .subscription
                .as_mut()
                .expect("the Files command targets the current subscription")
                .advance();
        }
        false
    }

    fn file_cache_entries(&self) -> Vec<PageCacheEntry> {
        self.transport.file_cache.borrow().entries()
    }

    fn invalidate_file_cache(
        &mut self,
        entries: &[PageCacheEntry],
        reason: ResourceCacheInvalidation,
    ) {
        self.transport.file_cache.borrow_mut().invalidate(entries);
        if matches!(reason, ResourceCacheInvalidation::Changed) {
            for page in self
                .stack
                .iter_mut()
                .chain(&mut self.cached)
                .chain(self.inactive_tabs.values_mut().flatten())
            {
                page.file_cache_invalidated(entries);
            }
        }
    }

    fn clear_file_cache(&self) {
        self.transport.file_cache.borrow_mut().clear();
    }

    pub(crate) fn set_files_available(&mut self, available: bool) {
        if available {
            if self.verifying_file_rows() {
                self.update(ResourceEvent::Resize);
            }
        } else {
            self.clear_file_cache();
            for page in self
                .stack
                .iter_mut()
                .chain(&mut self.cached)
                .chain(self.inactive_tabs.values_mut().flatten())
            {
                page.revalidate_file_rows();
            }
        }
    }

    pub(crate) fn clear_cache(&self) {
        self.clear_file_cache();
        self.transport.render_cache.borrow_mut().clear();
        self.transport.announced_cache.borrow_mut().take();
    }

    pub(crate) fn invalidate_cache(
        &mut self,
        entries: &[PageCacheEntry],
        reason: ResourceCacheInvalidation,
    ) {
        self.invalidate_file_cache(entries, reason);
        self.transport.render_cache.borrow_mut().invalidate(entries);
        for page in self
            .stack
            .iter_mut()
            .chain(&mut self.cached)
            .chain(self.inactive_tabs.values_mut().flatten())
        {
            page.invalidate_visible_projections(entries, reason);
        }
    }

    pub(crate) fn invalidate_patch_revision(&mut self) {
        if let Some(subscription) = self
            .stack
            .last_mut()
            .and_then(|page| page.subscription.as_mut())
        {
            subscription.patch_revision = None;
        }
    }

    pub(crate) fn cache_interest(&self) -> Option<ClientMessage> {
        let entries = self
            .file_cache_entries()
            .into_iter()
            .chain(self.transport.render_cache.borrow().entries().cloned())
            .collect::<HashSet<_>>();
        let mut announced = self.transport.announced_cache.borrow_mut();
        if announced.as_ref() == Some(&entries) {
            return None;
        }
        let request = ResourceRequest::CacheInterest {
            entries: entries.iter().cloned().collect(),
        };
        *announced = Some(entries);
        Some(ClientMessage::Resource { request })
    }

    pub(crate) fn take_register(&mut self) -> Option<char> {
        let page = self.stack.last_mut()?;
        page.subscription_id()?;
        page.register.take()
    }

    pub(crate) fn open_git_comparison(
        &mut self,
        side: zess_git::DiffSide,
        target: zess_git::DiffTarget,
    ) {
        self.update(ResourceEvent::OpenGitComparison { side, target });
    }

    pub(crate) fn request_project_comparison(
        &self,
        subscription_id: u64,
        request_id: u64,
        side: zess_git::DiffSide,
        target: zess_git::DiffTarget,
    ) {
        self.transport
            .requests
            .borrow_mut()
            .push(ClientMessage::Resource {
                request: ResourceRequest::ProjectComparison {
                    subscription_id,
                    request_id,
                    side,
                    target,
                },
            });
    }

    pub(crate) fn open_git_symbol(
        &mut self,
        side: zess_git::DiffSide,
        target: zess_git::DiffTarget,
        source: zess_plugin::SymbolSourceFingerprint,
    ) {
        self.update(ResourceEvent::OpenGitSymbol {
            side,
            target,
            source,
        });
    }

    pub(crate) fn scope(&self) -> Option<&str> {
        if self.suspended {
            return None;
        }
        let page = self
            .stack
            .last()
            .filter(|page| page.subscription.is_some() || page.has_local_outline())?;
        Some(
            page.previews
                .scope()
                .unwrap_or(page.position.source.kind.as_str()),
        )
    }

    pub(crate) fn kind(&self) -> Option<&str> {
        if self.suspended {
            return None;
        }
        let page = self
            .stack
            .last()
            .filter(|page| page.subscription.is_some() || page.has_local_outline())?;
        Some(
            page.previews
                .kind()
                .unwrap_or(page.position.source.kind.as_str()),
        )
    }

    pub(crate) fn mode(&self) -> Option<ModeId> {
        self.stack.last().filter(|page| page.ready()).map(|page| {
            page.previews.mode().map_or(page.position.mode, |name| {
                self.identities().intern_mode(name)
            })
        })
    }

    pub(crate) fn key_context(
        &self,
        catalog: Option<&BindingCatalog>,
        allow_filter_list: bool,
    ) -> Option<(Vec<KeyScopeId>, ModeId)> {
        let scope = self.scope()?;
        let kind = self.kind().unwrap_or(scope);
        let identities = self.identities();
        let scope_id = |name: &str| identities.intern_scope(name);
        let mut scopes = vec![scope_id("global")];
        match kind {
            "preview-items" => scopes.extend([
                scope_id("data"),
                scope_id("preview-source"),
                scope_id("preview"),
            ]),
            "diff" | "diff-text" => {
                let formatted = self.can_toggle_diff_text();
                if kind == "diff-text" || formatted {
                    scopes.push(scope_id("text"));
                }
                scopes.push(scope_id("preview"));
                if formatted {
                    scopes.push(scope_id("diff-formatted"));
                }
                if kind == "diff-text" && scope != kind {
                    scopes.push(scope_id(scope));
                }
            }
            "preview" | "preview-rows" => {
                if kind == "preview" {
                    scopes.push(scope_id("text"));
                }
                scopes.push(scope_id("preview-source"));
                scopes.push(scope_id("preview"));
            }
            _ => {
                if allow_filter_list && self.filter_target_id(catalog).is_some() {
                    scopes.push(KeyScopeId::FILTER_LIST);
                }
                scopes.push(scope_id("data"));
            }
        }
        if self.has_multi_buffer_outline() {
            scopes.push(scope_id("git-project-symbols"));
        }
        if scopes.last().is_none_or(|last| *last != scope_id(kind)) {
            scopes.push(scope_id(kind));
        }
        if scope != kind && kind != "diff-text" {
            scopes.push(scope_id(scope));
        }
        Some((scopes, self.mode().unwrap_or(ModeId::NORMAL)))
    }

    pub(crate) fn allow_preview_focus(&mut self, kind: &str, event: &str) {
        if let Some(page) = self.stack.last_mut()
            && page.position.source.kind.as_str() == kind
            && page.cache_policy.uses_file_tree()
            && matches!(event, "find" | "toggle_ignored")
        {
            page.forget_cached_projections(&mut self.transport.render_cache.borrow_mut());
        }
        if let Some(page) = self.stack.last_mut()
            && page.position.source.kind.as_str() == kind
            && (event == "preview"
                || (event == "open" && matches!(kind, "git" | "git-commit-files")))
        {
            // A preview reply for this generation refers to the current selection.
            page.preview_focus = PreviewFocus::Requested(page.generation());
        }
    }

    pub(crate) fn focus_changed(&mut self) {
        if let Some(page) = self.stack.last_mut() {
            page.preview_focus = PreviewFocus::Local(page.generation());
            page.position.preview = None;
            if let Some(subscription) = &mut page.subscription {
                subscription.cancel_fullscreen_navigation();
            }
        }
    }

    pub(crate) fn stack_positions(&self) -> Vec<PagePosition> {
        self.stack.iter().map(Page::snapshot).collect()
    }

    pub(crate) fn set_stack_positions(&mut self, positions: Vec<PagePosition>, suspended: bool) {
        let previous = self.active_page_id().filter(|_| !self.suspended);
        let next = positions
            .last()
            .filter(|_| !suspended)
            .map(|position| position.page_id);
        let switched = previous != next;
        if switched && previous.is_some() {
            self.release(false);
        }

        let mut pages = self
            .stack
            .drain(..)
            .map(|page| (page.position.page_id, page))
            .collect::<BTreeMap<_, _>>();
        for position in positions {
            let page = pages
                .remove(&position.page_id)
                .or_else(|| {
                    self.cached
                        .iter()
                        .position(|p| p.position.page_id == position.page_id)
                        .map(|index| self.cached.remove(index))
                })
                .unwrap_or_else(|| Page::restore(position, &self.workspace, &self.transport));
            self.stack.push(page);
        }
        self.suspended = suspended;

        if switched && next.is_some() {
            self.subscribe();
        }
    }

    pub(crate) fn clone_stack_position<M: Clone>(
        &self,
        position: &PagePosition<M>,
    ) -> PagePosition<M> {
        PagePosition {
            page_id: self.transport.allocate_page(),
            clone_from: Some(PageSplit {
                source: position.page_id,
                model: position.model_id(),
            }),
            ..position.clone()
        }
    }

    pub(crate) fn stack_page_info(
        &self,
        position: &PagePosition,
    ) -> (String, Option<PageId>, bool) {
        let kind = position.source.kind.as_str();
        let title = self
            .stack
            .iter()
            .find(|page| page.position.page_id == position.page_id)
            .map(|page| page.display.title.as_str())
            .filter(|title| !title.is_empty())
            .unwrap_or(kind);
        let model = position.model_id();
        let modified = self.transport.modified_models.borrow().contains(&model);
        let editable = kind == "files" || modified;
        (title.to_owned(), editable.then_some(model), modified)
    }

    pub(crate) fn mark_stack_page_saved(&self, model: PageId) {
        self.transport.modified_models.borrow_mut().remove(&model);
    }

    pub(crate) fn split(&self) -> anyhow::Result<Self> {
        let source = self.stack.last().expect("split requires a visible page");
        let mut pages = self.sibling();
        pages.last_search.clone_from(&self.last_search);
        let mut position = self.clone_stack_position(&source.position);
        position.files_expanded = source.files_expansion();
        let page_id = position.page_id;
        pages.stack.push(Page {
            position,
            display: source.display.clone(),
            columns: source.columns.clone(),
            item_count: source.item_count,
            item_filter_domain: source.item_filter_domain,
            cache_policy: source.cache_policy,
            rows: source.rows.split(),
            options: source.options.clone(),
            previews: source.previews.split()?,
            preview_primary: source.preview_primary.clone(),
            document_scoped: source.document_scoped,
            ..Page::new(
                page_id,
                source.position.source.clone(),
                source.position.source_buffer,
                self.transport.clone(),
            )
        });
        pages.subscribe();
        Ok(pages)
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    pub(crate) fn active_page_id(&self) -> Option<PageId> {
        self.stack.last().map(|page| page.position.page_id)
    }

    pub(crate) fn suspend(&mut self) {
        self.release(false);
        self.suspended = true;
    }

    pub(crate) fn resume(&mut self) {
        if self.suspended {
            self.suspended = false;
            self.subscribe();
        }
    }

    pub(crate) fn return_to_document(&mut self) {
        self.release(false);
        self.cached.extend(
            self.stack
                .drain(..)
                .filter(|page| page.multi_buffer().is_none()),
        );
        self.suspended = false;
    }

    pub(crate) fn open(&mut self, kind: &str, argument: Value) {
        let source = PageSource {
            kind: kind.into(),
            argument,
        };
        if let Some(page) = self.stack.last()
            && page.position.source == source
        {
            if !self.suspended {
                return;
            }
            if !page.document_scoped || page.position.source_buffer == self.source_buffer {
                let position = self.clone_stack_position(&page.snapshot());
                self.stack
                    .push(Page::restore(position, &self.workspace, &self.transport));
                self.resume();
                return;
            }
        }

        let source_buffer = if self.suspended {
            self.suspended = false;
            self.source_buffer
        } else {
            self.release(false);
            self.stack
                .last()
                .map_or(self.source_buffer, |page| page.position.source_buffer)
        };
        let parent = self.active_page_id();
        let tab = self.inactive_tabs.iter().find_map(|(address, stack)| {
            let page = stack.first().unwrap();
            (address.0 == parent
                && page.position.source == source
                && (!page.document_scoped || page.position.source_buffer == source_buffer))
                .then(|| address.clone())
        });
        if let Some(tab) = tab {
            self.stack.extend(self.inactive_tabs.remove(&tab).unwrap());
            self.subscribe();
            return;
        }
        let mut page = if let Some(index) = self.cached.iter().position(|page| {
            page.position.source == source
                && (!page.document_scoped || page.position.source_buffer == source_buffer)
        }) {
            self.cached.remove(index)
        } else {
            Page::new(
                self.transport.allocate_page(),
                source,
                source_buffer,
                self.transport.clone(),
            )
        };
        page.position.source_buffer = source_buffer;
        page.previews.set_root(&self.workspace);
        self.stack.push(page);
        self.subscribe();
    }

    fn discard_inactive_tab(&mut self, stack: Vec<Page>) {
        for page in stack {
            let page_id = page.position.page_id;
            self.discard_child_tabs(page_id);
            if page.has_local_outline() {
                continue;
            }
            self.transport.file_cache.borrow_mut().forget_page(page_id);
            self.transport
                .requests
                .borrow_mut()
                .push(ClientMessage::Resource {
                    request: ResourceRequest::Discard { page_id },
                });
        }
    }

    fn discard_child_tabs(&mut self, parent: PageId) {
        let tabs: Vec<_> = self
            .inactive_tabs
            .keys()
            .filter(|(owner, _, _)| *owner == Some(parent))
            .cloned()
            .collect();
        for tab in tabs {
            let stack = self.inactive_tabs.remove(&tab).unwrap();
            self.discard_inactive_tab(stack);
        }
    }

    pub(crate) fn cache_stack_top(&mut self) {
        self.suspend();
        if let Some(page) = self.stack.pop()
            && page.multi_buffer().is_none()
        {
            self.cached.push(page);
        }
    }

    pub(crate) fn close(&mut self, force: bool) -> bool {
        let Some(page) = self.stack.last() else {
            return false;
        };
        if page.modified() && !force {
            self.effects.push(HostRequest::Message {
                text: "Buffer has unsaved changes".into(),
            });
            return true;
        }
        self.release(force);
        let page = self.stack.pop().unwrap();
        if force {
            self.discard_child_tabs(page.position.page_id);
        } else if page.multi_buffer().is_none() {
            self.cached.push(page);
        }
        self.subscribe();
        true
    }

    fn switch_page(
        &mut self,
        group: &str,
        current: &str,
        target: &str,
        kind: &str,
        argument: &Value,
        source: Option<&PageNavigationSource>,
    ) {
        let Some(source) = source else {
            if self
                .stack
                .last()
                .is_none_or(|page| page.position.source.kind.as_str() != kind)
            {
                self.release(false);
                self.cached.extend(self.stack.pop());
                self.open(kind, argument.clone());
            }
            return;
        };
        if self
            .stack
            .last()
            .is_none_or(|page| page.position.source.kind.as_str() != source.kind)
        {
            self.effects.push(HostRequest::Message {
                text: format!("command requires a {} buffer", source.kind),
            });
            return;
        }
        if current == target {
            return;
        }
        let root = self
            .stack
            .iter()
            .rposition(|page| page.position.source.kind.as_str() == source.tab_kind)
            .unwrap_or(self.stack.len() - 1);
        let parent = root
            .checked_sub(1)
            .map(|index| self.stack[index].position.page_id);

        self.release(false);
        let outgoing = self.stack.split_off(root);
        if let Some(replaced) = self
            .inactive_tabs
            .insert((parent, group.into(), current.into()), outgoing)
        {
            self.discard_inactive_tab(replaced);
        }
        if let Some(incoming) = self
            .inactive_tabs
            .remove(&(parent, group.into(), target.into()))
        {
            self.stack.extend(incoming);
            self.subscribe();
        } else {
            self.open(kind, argument.clone());
        }
    }

    fn update(&mut self, event: ResourceEvent) {
        if matches!(event, ResourceEvent::Refresh)
            && let Some(page) = self.stack.last_mut()
            && page.cache_policy.uses_file_tree()
        {
            self.transport.file_cache.borrow_mut().clear();
            page.revalidate_file_rows();
        }
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        if page.has_local_outline() {
            return;
        }
        if matches!(page.rows, PageRows::WorkspaceSearch(_)) {
            match event {
                ResourceEvent::Select { .. }
                | ResourceEvent::FilterChanged
                | ResourceEvent::ModeChanged
                | ResourceEvent::Resize
                | ResourceEvent::Register => return,
                ResourceEvent::Refresh => page.begin_workspace_search_refresh(),
                _ => {}
            }
        }
        if page.subscription.is_some() && matches!(event, ResourceEvent::Select { .. }) {
            self.transport
                .render_cache
                .borrow_mut()
                .show_previous_preview(page, self.width, self.height);
        } else if matches!(
            event,
            ResourceEvent::FilterChanged
                | ResourceEvent::MiniBufferChanged { .. }
                | ResourceEvent::Refresh
        ) {
            page.forget_cached_projections(&mut self.transport.render_cache.borrow_mut());
        }
        if let Some(request) = page.update(event, self.width, self.height, !self.inactive) {
            self.transport.requests.borrow_mut().push(request);
        }
    }

    pub(crate) fn resize(&mut self, width: u16, height: u16) {
        if (self.width, self.height) != (width, height) {
            self.width = width;
            self.height = height;
            if let Some(page) = self.stack.last_mut() {
                page.forget_cached_projections(&mut self.transport.render_cache.borrow_mut());
            }
            self.update(ResourceEvent::Resize);
        }
    }

    pub(crate) fn set_focused(&mut self, focused: bool) {
        if self.inactive == focused {
            self.inactive = !focused;
            if !focused && let Some(page) = self.stack.last_mut() {
                page.preview_focus = PreviewFocus::Local(page.generation());
                if let Some(subscription) = &mut page.subscription {
                    subscription.cancel_fullscreen_navigation();
                }
            }
            self.update(ResourceEvent::Resize);
        }
    }

    pub(crate) fn file_references(&self) -> Option<(Option<String>, Vec<String>)> {
        self.stack
            .last()
            .filter(|page| page.subscription.is_some())?
            .previews
            .file_references()
    }

    pub(crate) fn preview_text(&mut self) -> Option<(&mut zess_text::TextBuffer, u64)> {
        self.stack
            .last_mut()
            .filter(|page| page.subscription.is_some())?
            .previews
            .text_view()
    }

    pub(crate) fn text_command(
        &mut self,
        name: &str,
        count: usize,
        registers: zess_text::Registers,
    ) -> Option<anyhow::Result<zess_text::TextEffect>> {
        self.stack
            .last_mut()
            .filter(|page| page.subscription.is_some())?
            .previews
            .text_command(name, count, registers)
    }

    pub(crate) fn text_input(
        &mut self,
        key: &str,
    ) -> Option<anyhow::Result<zess_text::TextEffect>> {
        self.stack
            .last_mut()
            .filter(|page| page.subscription.is_some())?
            .previews
            .text_input(key)
    }

    pub(crate) fn paste(&mut self, text: &str) -> Option<anyhow::Result<zess_text::TextEffect>> {
        self.stack
            .last_mut()
            .filter(|page| page.subscription.is_some())?
            .previews
            .paste(text)
    }

    pub(crate) fn poll_syntax(&mut self) -> bool {
        self.stack
            .last_mut()
            .filter(|page| page.subscription.is_some())
            .is_some_and(|page| page.previews.poll_syntax())
    }

    pub(crate) fn current_filter(&self) -> Option<&PageFilter> {
        self.stack.last()?.position.filter.as_ref()
    }

    pub(crate) fn set_mode(&mut self, mode: ModeId) {
        if let Some(page) = self.stack.last_mut()
            && page.position.mode != mode
        {
            let local_filter = (page.has_local_git_files() || page.has_local_file_rows())
                && (mode == ModeId::FILTER || page.position.mode == ModeId::FILTER);
            page.position.mode = mode;
            if page.has_local_outline() {
                page.publish_outline_header();
            } else if page.has_local_file_rows() && local_filter {
                page.display.header = page.file_filter_header();
            } else if !local_filter {
                self.update(ResourceEvent::ModeChanged);
            }
        }
    }

    pub(crate) fn prompt_changed(&mut self, purpose: &str, text: String, query_kind: FilterKind) {
        if let Some(page) = self.stack.last_mut() {
            if purpose == "diff-search" {
                if let Err(error) = page.previews.search(&text) {
                    self.effects.push(HostRequest::Error {
                        error: zess_error::ErrorReport::capture(&error),
                    });
                }
                return;
            }
            self.update(ResourceEvent::MiniBufferChanged {
                purpose: purpose.into(),
                text,
                query_kind,
            });
        }
    }

    pub(crate) fn submit_input(
        &mut self,
        purpose: &str,
        confirmation: Option<String>,
        text: &str,
        cancelled: bool,
    ) -> Option<CommandAction> {
        if purpose == "diff-search" {
            let page = self.stack.last_mut()?;
            if cancelled {
                page.previews.cancel_search();
            } else {
                page.previews.accept_search();
                self.last_search = text.into();
            }
            return None;
        }
        let page = self.stack.last()?;
        Some(CommandAction::PagePrompt {
            subscription_id: page.subscription_id()?,
            input: page.command_input(page.register.selected()),
            purpose: purpose.into(),
            confirmation,
            text: text.into(),
            cancelled,
        })
    }

    pub(crate) fn feed_key(&mut self, key: &str) -> bool {
        let Some(page) = self.stack.last_mut().filter(|page| page.ready()) else {
            return false;
        };
        if page.register.feed_key(key) {
            self.update(ResourceEvent::Register);
            return true;
        }
        let Some(jump) = page.jump.take() else {
            return false;
        };
        match jump.input(key) {
            zess_ui::JumpInput::Waiting(jump) => page.jump = Some(jump),
            zess_ui::JumpInput::Cancelled => {}
            zess_ui::JumpInput::Selected(id) => {
                if let Some(row) = page.display.rows.iter().position(|r| r.id == id) {
                    page.choose(row, false, page.item_rows(self.height).len());
                    self.update(ResourceEvent::Select {
                        navigation: ItemNavigation::Jump,
                    });
                }
            }
        }
        true
    }

    pub(crate) fn command(&mut self, name: &str, count: usize) -> bool {
        let count = count.max(1);
        if self.outline_command(name) || self.workspace_search_command(name) {
            return true;
        }
        if matches!(name, "git" | "files") {
            self.open(name, json!({}));
            return true;
        }
        if self.preview_command(name, count) {
            return true;
        }
        let Some(page) = self.stack.last_mut().filter(|page| page.ready()) else {
            return false;
        };
        match name {
            "data.select-register" => {
                page.register.begin();
                true
            }
            "data.goto-word" => {
                page.begin_jump(self.height);
                true
            }
            "q" | "quit" | "git-commit-files.back" => self.close(false),
            "q!" | "quit!" => self.close(true),
            "data.escape" | "preview.return" => {
                if page.previews.leave() {
                    self.focus_changed();
                    return true;
                }
                if name == "preview.return" {
                    return true;
                }
                if page.position.mode == ModeId::NORMAL
                    && page.position.selection.selected.len() <= 1
                {
                    if matches!(page.rows, PageRows::LocalItems) {
                        return true;
                    }
                    return self.close(false);
                }
                page.position.mode = ModeId::NORMAL;
                let primary = page.position.selection.primary.clone();
                page.position.selection = ItemSelection {
                    selected: primary.iter().cloned().collect(),
                    anchor: primary.clone(),
                    primary,
                };
                self.update(ResourceEvent::ModeChanged);
                true
            }
            "data.select-mode" => {
                page.position.mode = if page.position.mode == ModeId::SELECT {
                    ModeId::NORMAL
                } else {
                    ModeId::SELECT
                };
                page.position
                    .selection
                    .anchor
                    .clone_from(&page.position.selection.primary);
                self.update(ResourceEvent::ModeChanged);
                true
            }
            "data.keep-primary" => {
                page.position.selection.selected =
                    page.position.selection.primary.iter().cloned().collect();
                page.position
                    .selection
                    .anchor
                    .clone_from(&page.position.selection.primary);
                page.position.mode = ModeId::NORMAL;
                self.update(ResourceEvent::ModeChanged);
                true
            }
            "data.select-all" => {
                page.position.selection.selected = page
                    .display
                    .rows
                    .iter()
                    .filter(|row| !row.id.is_empty())
                    .map(|row| row.id.clone())
                    .collect();
                self.update(ResourceEvent::Select {
                    navigation: ItemNavigation::Jump,
                });
                true
            }
            "data.refresh" => {
                self.update(ResourceEvent::Refresh);
                true
            }
            _ => self.navigate_items(name, count),
        }
    }

    fn preview_command(&mut self, name: &str, count: usize) -> bool {
        if name == "diff.edit-source" && self.request_live_diff(true) {
            return true;
        }
        if name == "diff.toggle-text"
            && self.stack.last().is_some_and(|page| {
                page.previews.focused_slot() == Some(DiffSide::Unstaged.as_str())
                    && page
                        .live_diff
                        .as_ref()
                        .is_some_and(|editor| editor.fallback)
            })
            && self.request_live_diff(true)
        {
            return true;
        }
        let Some(page) = self.stack.last_mut().filter(|page| page.ready()) else {
            return false;
        };
        let focused_slot = page.previews.focused_slot().map(str::to_owned);
        if page.previews.command(name, count) {
            if page.previews.focused_slot() != focused_slot.as_deref() {
                self.focus_changed();
            }
            return true;
        }
        match name {
            "diff.apply-selection" | "git-diff.stage-hunk" | "git-diff.unstage-hunk"
                if !matches!(page.rows, PageRows::LocalItems) =>
            {
                let hunk_side = match name {
                    "git-diff.stage-hunk" => Some(DiffSide::Unstaged),
                    "git-diff.unstage-hunk" => Some(DiffSide::Staged),
                    _ => None,
                };
                let subscription = page.subscription.as_ref().unwrap();
                match subscription
                    .patch_revision
                    .ok_or_else(|| {
                        anyhow::anyhow!("wait for the current Git preview to finish loading")
                    })
                    .and_then(|revision| page.previews.selected_patch(revision, hunk_side))
                {
                    Ok(request) => self.actions.push(CommandAction::ApplyPagePatch {
                        subscription_id: subscription.id,
                        request,
                    }),
                    Err(error) => self.effects.push(HostRequest::Error {
                        error: zess_error::ErrorReport::capture(&error),
                    }),
                }
                true
            }
            "diff.search-forward" | "diff.search-backward" => {
                if page.previews.begin_search(name == "diff.search-forward") {
                    self.effects.push(HostRequest::MiniBuffer {
                        purpose: "diff-search".into(),
                        text: String::new(),
                        mode: zess_plugin::MiniBufferMode::Text,
                        key_scope: None,
                        confirmation: None,
                    });
                }
                true
            }
            "diff.search-next" | "diff.search-previous" => {
                if let Err(error) = page
                    .previews
                    .repeat_search(&self.last_search, name == "diff.search-next")
                {
                    self.effects.push(HostRequest::Error {
                        error: zess_error::ErrorReport::capture(&error),
                    });
                }
                true
            }
            "diff.edit-source" | "preview.open-source" => {
                self.open_preview_source(name == "diff.edit-source");
                true
            }
            _ => false,
        }
    }

    fn open_preview_source(&mut self, fullscreen: bool) {
        let page = self
            .stack
            .last()
            .expect("a ready page should be active when opening its preview source");
        if page.verifying_file_rows() {
            self.effects.push(HostRequest::Message {
                text: "wait for Files to finish loading".into(),
            });
            return;
        }
        let event = match page.previews.source() {
            Ok(PreviewSource::Commit { commit, path, line }) => ResourceEvent::CommitSource {
                commit,
                path,
                line,
                fullscreen,
            },
            Ok(PreviewSource::Worktree { path, line }) => ResourceEvent::OpenSource {
                path,
                line,
                fullscreen,
            },
            Ok(PreviewSource::Directory { path }) => {
                self.open("files", json!({"path": path}));
                return;
            }
            Err(error) => {
                self.effects.push(HostRequest::Error {
                    error: zess_error::ErrorReport::capture(&error),
                });
                return;
            }
        };
        self.update(event);
    }

    fn navigate_items(&mut self, name: &str, count: usize) -> bool {
        let Some(page) = self.stack.last_mut() else {
            return false;
        };
        let height = page.item_rows(self.height).len();
        let rows = &page.display.rows;
        let primary = page.position.selection.primary.as_ref();
        let current = rows
            .iter()
            .position(|row| Some(&row.id) == primary)
            .unwrap_or(0);
        let step = |down: bool, count: usize| {
            if down {
                rows.iter()
                    .enumerate()
                    .skip(current + 1)
                    .filter(|(_, row)| !row.id.is_empty())
                    .take(count)
                    .last()
                    .map(|(row, _)| row)
            } else {
                rows.iter()
                    .enumerate()
                    .take(current)
                    .rev()
                    .filter(|(_, row)| !row.id.is_empty())
                    .take(count)
                    .last()
                    .map(|(row, _)| row)
            }
            .unwrap_or(current)
        };
        let mut page_scroll = None;
        let target = match name {
            "data.move-down" | "data.extend-lines" => step(true, count),
            "data.move-up" => step(false, count),
            "data.goto-first" | "data.goto-last" if count > 1 => rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.id.is_empty())
                .take(count)
                .last()
                .map_or(0, |(row, _)| row),
            "data.goto-first" => rows.iter().position(|row| !row.id.is_empty()).unwrap_or(0),
            "data.goto-last" => rows.iter().rposition(|row| !row.id.is_empty()).unwrap_or(0),
            "data.page-half-down" | "data.page-half-up" => {
                let down = name == "data.page-half-down";
                let direction = if down {
                    zess_ui::ScrollDirection::Down
                } else {
                    zess_ui::ScrollDirection::Up
                };
                let scroll = zess_ui::HalfPageScroll::new(height, count, direction);
                let target = step(down, scroll.distance());
                page_scroll = Some(scroll.viewport_start(page.position.scroll, target, 5));
                target
            }
            "data.copy-selection-down" => {
                let target = step(true, 1);
                if let Some(row) = rows.get(target) {
                    let selection = &mut page.position.selection;
                    if !selection.selected.contains(&row.id) {
                        selection.selected.push(row.id.clone());
                    }
                    selection.primary = Some(row.id.clone());
                    selection.anchor = Some(row.id.clone());
                    page.position.scroll =
                        zess_ui::scroll_with_margin(page.position.scroll, target, height, 5);
                    self.update(ResourceEvent::Select {
                        navigation: ItemNavigation::Step,
                    });
                }
                return true;
            }
            _ => return false,
        };
        if page.choose(target, name == "data.extend-lines", height) {
            if let Some(scroll) = page_scroll {
                page.position.scroll = scroll;
            }
            let navigation = if count == 1
                && matches!(
                    name,
                    "data.move-up" | "data.move-down" | "data.extend-lines"
                ) {
                ItemNavigation::Step
            } else {
                ItemNavigation::Jump
            };
            self.update(ResourceEvent::Select { navigation });
        }
        true
    }

    pub(crate) fn request(&mut self, request: &HostRequest, count: usize) -> bool {
        match request {
            HostRequest::Navigate {
                navigation: Navigation::Back,
            }
            | HostRequest::Close => return self.close(false),
            HostRequest::OpenBuffer { kind, argument, .. }
            | HostRequest::Navigate {
                navigation: Navigation::Push { kind, argument, .. },
            } => self.open(kind, argument.clone()),
            HostRequest::Navigate {
                navigation:
                    Navigation::Page {
                        group,
                        current,
                        page,
                        kind,
                        argument,
                        source,
                    },
            } => self.switch_page(group, current, page, kind, argument, source.as_ref()),
            HostRequest::Action { name, .. } => return self.command(name, count),
            HostRequest::BufferEvent { kind, event, .. } if self.scope() == Some(kind.as_str()) => {
                return self.command(&format!("{kind}.{event}"), count);
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn mouse(
        &mut self,
        event: &MouseEvent,
        scroll_lines: usize,
    ) -> Option<PageMouseHit> {
        if self.suspended {
            return None;
        }
        if event.kind != MouseKind::Release
            && (event.column >= self.width || event.row >= self.height.saturating_sub(1))
        {
            return None;
        }
        let page = self.stack.last_mut().filter(|page| page.ready())?;
        let item_rows = page.item_rows(self.height);
        let height = item_rows.len();
        let register_cleared = if matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick) {
            page.jump = None;
            page.register.cancel()
        } else {
            false
        };
        let previous_focus = page.previews.focused_slot().map(str::to_owned);
        if page.previews.mouse(event, scroll_lines) {
            if event.kind != MouseKind::Drag {
                page.dragging = false;
            }
            let focus_changed = page.previews.focused_slot() != previous_focus.as_deref();
            if register_cleared {
                self.update(ResourceEvent::Register);
            }
            if focus_changed {
                self.focus_changed();
            }
            return Some(PageMouseHit::Handled);
        }
        let mut hit = PageMouseHit::Handled;
        match event.kind {
            MouseKind::ScrollDown | MouseKind::ScrollUp => {
                page.dragging = false;
                let lines = isize::try_from(scroll_lines).unwrap_or(isize::MAX);
                let delta = if event.kind == MouseKind::ScrollUp {
                    -lines
                } else {
                    lines
                };
                page.position.scroll = page.position.scroll.saturating_add_signed(delta).min(
                    zess_ui::scroll_limit_with_margin(page.display.rows.len(), height, 5),
                );
            }
            MouseKind::Press | MouseKind::DoubleClick | MouseKind::Drag => {
                let extend = event.kind == MouseKind::Drag;
                if extend && !page.dragging {
                    return Some(hit);
                }
                page.previews.leave();
                let row = usize::from(event.row);
                let chosen = if item_rows.contains(&row) {
                    let row_offset = row - item_rows.start;
                    let item_index = page.position.scroll + row_offset;
                    page.choose(item_index, extend, height)
                } else {
                    false
                };
                if chosen {
                    page.dragging = true;
                    page.jump = None;
                    if matches!(event.kind, MouseKind::DoubleClick)
                        && let Some(name) = page
                            .options
                            .get("double-click-command")
                            .and_then(Value::as_str)
                    {
                        page.dragging = false;
                        hit = PageMouseHit::Command(name.into());
                    }
                    self.update(ResourceEvent::Select {
                        navigation: ItemNavigation::Jump,
                    });
                } else if register_cleared {
                    self.update(ResourceEvent::Register);
                }
                if previous_focus.is_some() {
                    self.focus_changed();
                }
            }
            MouseKind::Release => page.dragging = false,
        }
        Some(hit)
    }

    pub(crate) fn render(
        &mut self,
        frame: &mut Frame,
        config: Option<&StatusConfig>,
        statuslines: &mut Statuslines,
        focused: bool,
    ) -> bool {
        self.render_with_documents(frame, config, statuslines, focused, None)
    }

    pub(crate) fn render_with_documents(
        &mut self,
        frame: &mut Frame,
        config: Option<&StatusConfig>,
        statuslines: &mut Statuslines,
        focused: bool,
        documents: Option<&mut Documents>,
    ) -> bool {
        if self.suspended {
            return false;
        }
        let Some(page) = self.stack.last_mut() else {
            return false;
        };
        if !page.ready() {
            return false;
        }
        presentation::render(frame, page, config, statuslines, focused, documents);
        if focused {
            if let Some(jump) = &page.jump {
                frame.prompt = jump.prompt();
            } else if page.register.is_choosing() {
                frame.prompt = "Select register".into();
            }
        }
        true
    }

    pub(crate) fn snapshot(&self) -> PageWorkspace {
        let mut workspace = PageWorkspace {
            stack: self.stack_positions(),
            cached: self.cached.iter().map(Page::snapshot).collect(),
            inactive_tabs: self
                .inactive_tabs
                .iter()
                .map(|((parent, group, tab), pages)| PageTabPosition {
                    parent: *parent,
                    group: group.clone(),
                    tab: tab.clone(),
                    stack: pages.iter().map(Page::snapshot).collect(),
                })
                .collect(),
            suspended: self.suspended,
            modified_models: BTreeSet::new(),
        };
        workspace.set_modified_models(&self.transport.modified_models.borrow());
        workspace
    }

    pub(crate) fn restore(
        &mut self,
        workspace: PageWorkspace,
        command_origin: Option<(PageId, u64)>,
    ) {
        self.release(false);
        self.suspended = workspace.suspended;
        {
            let mut watermarks = self.transport.page_watermarks.borrow_mut();
            let mut modified = self.transport.modified_models.borrow_mut();
            for page in workspace.positions() {
                modified.remove(&page.model_id());
                let PageId {
                    context_epoch,
                    sequence,
                } = page.page_id;
                let last = watermarks.entry(context_epoch).or_default();
                *last = (*last).max(sequence);
            }
            modified.extend(workspace.modified_models);
        }
        self.stack = workspace
            .stack
            .into_iter()
            .map(|position| Page::restore(position, &self.workspace, &self.transport))
            .collect();
        self.cached = workspace
            .cached
            .into_iter()
            .map(|position| Page::restore(position, &self.workspace, &self.transport))
            .collect();
        self.inactive_tabs = workspace
            .inactive_tabs
            .into_iter()
            .filter(|tab| !tab.stack.is_empty())
            .map(|tab| {
                (
                    (tab.parent, tab.group, tab.tab),
                    tab.stack
                        .into_iter()
                        .map(|position| Page::restore(position, &self.workspace, &self.transport))
                        .collect(),
                )
            })
            .collect();
        self.subscribe();
        if let Some((page_id, first_id)) = command_origin
            && let Some(page) = self
                .stack
                .last_mut()
                .filter(|page| page.position.page_id == page_id)
            && let Some(subscription) = &mut page.subscription
        {
            subscription.first_id = first_id;
        }
    }

    pub(crate) fn take_requests(&self) -> Vec<ClientMessage> {
        std::mem::take(&mut *self.transport.requests.borrow_mut())
    }

    pub(crate) fn take_ready_requests(&self, documents: &Documents) -> Vec<ClientMessage> {
        self.transport
            .requests
            .borrow_mut()
            .extract_if(.., |message| match message {
                ClientMessage::Resource {
                    request: ResourceRequest::ProjectSymbols { targets, .. },
                } => documents.workspace_sources_ready(
                    &self.workspace,
                    &targets.iter().filter_map(|(side, target)| {
                        (*side == DiffSide::Unstaged).then_some(target.path.as_str())
                    }),
                ),
                _ => true,
            })
            .collect()
    }

    pub(crate) fn take_actions(&mut self) -> Vec<CommandAction> {
        std::mem::take(&mut self.actions)
    }

    pub(crate) fn take_effects(&mut self) -> Vec<HostRequest> {
        std::mem::take(&mut self.effects)
    }
}
