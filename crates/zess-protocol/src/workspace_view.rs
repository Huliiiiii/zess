use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize};
use zess_plugin::{
    ItemSelection,
    review::{ReviewDraft, ReviewDraftTarget},
};

use crate::{ProjectTransaction, ProjectTransactionId, TextRange, resource::PageId};

pub mod layout;
pub mod pages;

pub use layout::{Axis, Direction, DocumentPane, DocumentPanes, PanePosition};
pub use pages::PagePosition;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentViewState {
    pub ranges: Vec<TextRange>,
    pub primary: usize,
    pub mode: String,
    pub scroll: usize,
    pub horizontal_scroll: usize,
    /// First visible character when the user scrolled a wrapped view away from the cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapped_anchor: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentLayer {
    pub buffer_id: u64,
    pub previous: DocumentPane,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagerPosition {
    pub target: u64,
    pub selection: ItemSelection,
    pub scroll: usize,
    pub selecting: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectPoint {
    pub path: String,
    pub baseline: bool,
    pub offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionSource {
    Baseline,
    Current,
}

impl SectionSource {
    pub const fn comparison_ranges(
        self,
        change: &zess_git::LineChange,
    ) -> (&std::ops::Range<usize>, &std::ops::Range<usize>) {
        match self {
            Self::Baseline => (&change.original, &change.modified),
            Self::Current => (&change.modified, &change.original),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffFocus {
    Current,
    Baseline,
    // The right column visits a deleted line in the read-only baseline.
    SplitDeletion,
}

impl DiffFocus {
    pub const fn from_baseline(baseline: bool) -> Self {
        if baseline {
            Self::Baseline
        } else {
            Self::Current
        }
    }

    pub const fn is_baseline(self) -> bool {
        matches!(self, Self::Baseline | Self::SplitDeletion)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectSelection {
    pub anchor: ProjectPoint,
    pub head: ProjectPoint,
    pub split_side: Option<SectionSource>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SectionPosition {
    pub baseline: DocumentViewState,
    pub focus: DiffFocus,
    pub current: Option<DocumentViewState>,
    pub fold_overrides: Vec<std::ops::Range<usize>>,
    pub cursor_on_closed_fold: Option<(bool, usize)>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectEditorPosition {
    pub explicit_comparison: Option<(String, zess_git::DiffSide)>,
    pub selection: Option<ProjectSelection>,
    pub cursor: Option<(bool, usize)>,
    pub top_line: Option<(bool, usize)>,
    pub folds_open: bool,
    pub sections: BTreeMap<String, SectionPosition>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectPosition {
    pub active_path: String,
    pub top_path: String,
    pub top_row: usize,
    pub split: bool,
    #[serde(deserialize_with = "deserialize_id_map")]
    pub documents: BTreeMap<u64, DocumentViewState>,
    #[serde(default)]
    pub editor: Box<ProjectEditorPosition>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectEditsPosition {
    /// File indices follow the transaction's document order. Row zero is the header.
    pub active_file: usize,
    pub top_file: usize,
    pub top_row: usize,
    pub viewport_size: Option<(usize, usize)>,
    pub inline_edits: BTreeSet<ProjectTransactionId>,
    pub documents: Vec<Option<ProjectDocumentPosition>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectDocumentPosition {
    pub view: DocumentViewState,
    /// Visible source lines in the matching document version.
    pub excerpts: Vec<std::ops::Range<usize>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SidebarPosition {
    pub selection: ItemSelection,
    pub scroll: usize,
    #[serde(default)]
    pub selecting: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LayerContent {
    Document {
        buffer_id: u64,
        position: Option<DocumentViewState>,
    },
    Page(Box<PagePosition>),
    Manager(ManagerPosition),
    ProjectDiff {
        buffer_ids: Vec<u64>,
        position: ProjectPosition,
    },
    ProjectEdits {
        transaction: ProjectTransaction,
        position: ProjectEditsPosition,
    },
    GitSidebar {
        target: Option<u64>,
        position: SidebarPosition,
    },
}

impl LayerContent {
    pub fn document_ids(&self) -> impl Iterator<Item = &u64> {
        let (ids, edits): (&[u64], &[crate::ProjectDocumentEdit]) = match self {
            Self::Document { buffer_id, .. } => (std::slice::from_ref(buffer_id), &[]),
            Self::ProjectDiff { buffer_ids, .. } => (buffer_ids, &[]),
            Self::ProjectEdits { transaction, .. } => (&[], &transaction.documents),
            Self::Page(_) | Self::Manager(_) | Self::GitSidebar { .. } => (&[], &[]),
        };
        ids.iter().chain(edits.iter().map(|edit| &edit.buffer_id))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    pub id: u64,
    /// Jumping back to another layer may remove this layer from the stack.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub temporary: bool,
    pub content: LayerContent,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WorkspaceDraftTarget {
    Page { purpose: String, inline: bool },
    Review(ReviewDraftTarget),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceDraft {
    pub target: WorkspaceDraftTarget,
    pub text: String,
    pub position: DocumentViewState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PanePages {
    pub view_id: u64,
    pub cached: Vec<PagePosition>,
    pub inactive_tabs: Vec<pages::PageTabPosition>,
}

impl PanePages {
    pub fn positions(&self) -> impl Iterator<Item = &PagePosition> {
        self.cached
            .iter()
            .chain(self.inactive_tabs.iter().flat_map(|tab| &tab.stack))
            .flat_map(PagePosition::positions)
    }
}

/// Client positions retained by the running Session for the next attachment.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceView {
    pub text_panes: Option<DocumentPanes>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "deserialize_id_map"
    )]
    pub stacks: BTreeMap<u64, Vec<Layer>>,
    /// Highest allocated layer ID, including layers that have been removed.
    pub layer_watermark: u64,
    pub pages: Vec<PanePages>,
    pub modified_models: BTreeSet<PageId>,
    pub page_watermarks: Vec<PageId>,
    pub page_document: Option<DocumentLayer>,
    pub page_document_position: Option<DocumentViewState>,
    pub draft: Option<WorkspaceDraft>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_drafts: Vec<ReviewDraft>,
}

impl WorkspaceView {
    pub fn stack_documents(&self) -> impl Iterator<Item = u64> + '_ {
        self.stacks
            .values()
            .flatten()
            .flat_map(|layer| layer.content.document_ids())
            .copied()
    }

    pub fn stack_pages(&self) -> impl Iterator<Item = &PagePosition> {
        self.stacks
            .values()
            .flatten()
            .filter_map(|layer| match &layer.content {
                LayerContent::Page(page) => Some(page.as_ref()),
                _ => None,
            })
            .flat_map(PagePosition::positions)
    }
}

// Internally tagged messages buffer JSON object keys as strings before decoding the view.
fn deserialize_id_map<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<BTreeMap<u64, T>, D::Error> {
    BTreeMap::<String, T>::deserialize(deserializer)?
        .into_iter()
        .map(|(key, layers)| Ok((key.parse().map_err(serde::de::Error::custom)?, layers)))
        .collect()
}
