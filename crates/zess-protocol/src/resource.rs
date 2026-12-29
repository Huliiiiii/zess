use serde::{Deserialize, Serialize};
use serde_json::Value;
use zess_plugin::{
    BufferKindName, FileTreeDirectory, FileTreeKey, ItemFilterDomain, ItemNavigation,
    ItemSelection, ItemSourceRevision, PageCachePolicy, PluginOutput, PreviewLayout, PreviewPane,
};
use zess_ui::DisplayRow;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PageId {
    pub context_epoch: u64,
    pub sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageCacheKey {
    Preview {
        primary: String,
        width: usize,
        height: usize,
    },
    FileTreeDirectory(FileTreeKey),
    Rows,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageCacheEntry {
    pub page_id: PageId,
    pub key: PageCacheKey,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceCacheInvalidation {
    Changed,
    Evicted,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PreviewProjection {
    pub panes: Vec<PreviewPane>,
    pub layout: PreviewLayout,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CachedPreview {
    pub entry: PageCacheEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<PreviewProjection>,
    pub focus: bool,
    /// Position of the preview among the page's ordered effects.
    pub request_index: usize,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CachedDirectory {
    pub entry: PageCacheEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<FileTreeDirectory>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CachedRows {
    pub entry: PageCacheEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Vec<DisplayRow>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ResourceCacheUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<CachedPreview>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directories: Vec<CachedDirectory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<CachedRows>,
}

impl ResourceCacheUpdate {
    const fn is_empty(&self) -> bool {
        self.preview.is_none() && self.directories.is_empty() && self.rows.is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageSplit {
    pub source: PageId,
    pub model: PageId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageSource {
    pub kind: BufferKindName,
    pub argument: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterKind {
    Plain,
    Glob,
    Regex,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageFilter {
    pub kind: FilterKind,
    pub text: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PageInput<M = String> {
    pub generation: u64,
    pub selection: ItemSelection,
    pub register: Option<char>,
    pub mode: M,
    pub filter: Option<PageFilter>,
    pub source_buffer: Option<u64>,
    pub width: usize,
    pub active: bool,
    pub preview_width: usize,
    pub preview_height: usize,
}

impl<M> PageInput<M> {
    pub fn map_mode<N>(self, map: impl FnOnce(M) -> N) -> PageInput<N> {
        PageInput {
            generation: self.generation,
            selection: self.selection,
            register: self.register,
            mode: map(self.mode),
            filter: self.filter,
            source_buffer: self.source_buffer,
            width: self.width,
            active: self.active,
            preview_width: self.preview_width,
            preview_height: self.preview_height,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PageCommandInput {
    pub generation: u64,
    pub selection: ItemSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_source_revision: Option<ItemSourceRevision>,
    pub register: Option<char>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceEvent {
    Select {
        navigation: ItemNavigation,
    },
    FileDirectories {
        paths: Vec<String>,
    },
    FilterChanged,
    SearchNextPage {
        start: zess_plugin::SearchCursor,
    },
    Register,
    OpenSource {
        path: String,
        line: usize,
        fullscreen: bool,
    },
    OpenGitComparison {
        side: zess_git::DiffSide,
        target: zess_git::DiffTarget,
    },
    OpenGitSymbol {
        side: zess_git::DiffSide,
        target: zess_git::DiffTarget,
        source: zess_plugin::SymbolSourceFingerprint,
    },
    CommitSource {
        commit: String,
        path: String,
        line: usize,
        fullscreen: bool,
    },
    MiniBufferChanged {
        purpose: String,
        text: String,
        query_kind: FilterKind,
    },
    ModeChanged,
    Resize,
    Refresh,
}

impl ResourceEvent {
    pub const fn supersedes_source_navigation(&self) -> bool {
        matches!(
            self,
            Self::Select { .. }
                | Self::FilterChanged
                | Self::MiniBufferChanged { .. }
                | Self::OpenSource { .. }
                | Self::OpenGitComparison { .. }
                | Self::OpenGitSymbol { .. }
                | Self::CommitSource { .. }
        )
    }
}

pub use zess_plugin::{PositionEncoding, ReferenceLocation, ResultCursor, ResultLocations};

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceRequest {
    ResolveResults {
        request_id: u64,
        locations: ResultLocations,
    },
    ReleaseResults {
        request_id: u64,
    },
    GitWorktree {
        subscription_id: u64,
    },
    /// Editable documents in all layers of this connection, including covered layers.
    StackDocuments {
        buffers: Vec<u64>,
    },
    /// The inventory of this connection's retained page projections.
    CacheInterest {
        entries: Vec<PageCacheEntry>,
    },
    Subscribe {
        subscription_id: u64,
        page_id: PageId,
        clone_from: Option<PageSplit>,
        source: PageSource,
        input: PageInput,
    },
    ProjectSymbols {
        subscription_id: u64,
        targets: Vec<(zess_git::DiffSide, zess_git::DiffTarget)>,
    },
    /// Supersedes only a pending project comparison for the same side and target.
    ProjectComparison {
        subscription_id: u64,
        request_id: u64,
        side: zess_git::DiffSide,
        target: zess_git::DiffTarget,
    },
    Update {
        subscription_id: u64,
        input: PageInput,
        event: ResourceEvent,
    },
    Discard {
        page_id: PageId,
    },
    DiscardModel {
        model: PageId,
    },
    Release {
        subscription_id: u64,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ProjectSymbol {
    pub side: zess_git::DiffSide,
    pub target: zess_git::DiffTarget,
    pub symbol: zess_plugin::OutlineSymbol,
    pub source: zess_plugin::SymbolSourceFingerprint,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PagePatch {
    pub revision: u64,
    pub side: zess_git::DiffSide,
    pub target: zess_git::DiffTarget,
    pub rows: Vec<std::ops::RangeInclusive<zess_git::patch::PatchRow>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectChange {
    Patch(PagePatch),
    Unstage {
        revision: u64,
        target: zess_git::DiffTarget,
        /// Zero-based HEAD and Index line ranges in document order.
        ranges: Vec<zess_git::LineChange>,
    },
    StageDeletion {
        path: String,
        index: zess_git::IndexIdentity,
    },
}

impl ProjectChange {
    pub fn path(&self) -> &str {
        match self {
            Self::Patch(patch) => &patch.target.path,
            Self::Unstage { target, .. } => &target.path,
            Self::StageDeletion { path, .. } => path,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct DocumentStage {
    pub index: zess_git::IndexIdentity,
    pub lines: Vec<std::ops::RangeInclusive<usize>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StagedHunk {
    pub change: zess_git::LineChange,
    pub rows: std::ops::RangeInclusive<zess_git::patch::PatchRow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "side", rename_all = "snake_case")]
pub enum GitComparison {
    Unstaged {
        target: zess_git::DiffTarget,
        baseline: zess_git::IndexSnapshot,
    },
    UnstagedDeletion {
        target: zess_git::DiffTarget,
        baseline: zess_git::IndexSnapshot,
    },
    Staged {
        target: zess_git::DiffTarget,
        baseline: String,
        patch_revision: Option<u64>,
        hunks: Vec<StagedHunk>,
    },
}

impl GitComparison {
    pub const fn is_temporary(&self) -> bool {
        matches!(self, Self::Staged { .. } | Self::UnstagedDeletion { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GitComparisonDocument {
    pub buffer_id: u64,
    pub comparison: GitComparison,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageDocument {
    pub buffer_id: u64,
    pub line: usize,
    pub fullscreen: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PageMetadata {
    pub view_id: u64,
    pub buffer_id: u64,
    pub options: serde_json::Value,
    #[serde(default)]
    pub item_filter_domain: ItemFilterDomain,
    #[serde(default)]
    pub cache_policy: PageCachePolicy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GitComparisonUnavailable {
    Binary,
    Failed {
        #[serde(flatten)]
        error: zess_error::ErrorReport,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum GitComparisonOutcome {
    Document(GitComparisonDocument),
    Symbol {
        document: GitComparisonDocument,
        version: u64,
    },
    Unavailable(GitComparisonUnavailable),
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceUpdateKind {
    #[default]
    Page,
    ResultDocuments {
        request_id: u64,
        outcome: Result<Vec<crate::DocumentRanges>, String>,
        next: Option<ResultCursor>,
    },
    SourceNavigation,
    GitComparison(GitComparisonOutcome),
    SubscriptionRejected,
    ProjectSymbols(Vec<ProjectSymbol>),
    ProjectComparison {
        request_id: u64,
        outcome: GitComparisonOutcome,
    },
}

impl ResourceUpdateKind {
    pub const fn temporary_comparison_document(&self) -> Option<u64> {
        let (Self::GitComparison(outcome) | Self::ProjectComparison { outcome, .. }) = self else {
            return None;
        };
        match outcome {
            GitComparisonOutcome::Document(document)
            | GitComparisonOutcome::Symbol { document, .. }
                if document.comparison.is_temporary() =>
            {
                Some(document.buffer_id)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ResourceUpdate {
    #[serde(default)]
    pub kind: ResourceUpdateKind,
    pub document_scoped: bool,
    pub subscription_id: u64,
    /// The generation of the page projection or the initiating source navigation.
    pub generation: u64,
    pub output: PluginOutput,
    #[serde(default, skip_serializing_if = "ResourceCacheUpdate::is_empty")]
    pub cache: ResourceCacheUpdate,
    pub document: Option<PageDocument>,
    pub metadata: Option<PageMetadata>,
}

impl std::fmt::Debug for ResourceUpdate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResourceUpdate")
            .field("subscription_id", &self.subscription_id)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}
