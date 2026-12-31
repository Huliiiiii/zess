use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use zess_ui::Display;

use crate::{BufferId, FileTree, HostRequest, ModeId, ViewId};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ItemSelection {
    #[serde(default)]
    pub primary: Option<String>,
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default)]
    pub anchor: Option<String>,
}

impl ItemSelection {
    pub fn selected_or_primary(&self) -> &[String] {
        if self.selected.is_empty() {
            self.primary.as_slice()
        } else {
            &self.selected
        }
    }

    pub fn reconcile(&mut self, rows: &[zess_ui::DisplayRow]) {
        let visible = rows
            .iter()
            .map(|row| row.id.as_str())
            .filter(|id| !id.is_empty())
            .collect::<std::collections::HashSet<_>>();
        let mut selected = std::collections::HashSet::new();
        self.selected
            .retain(|id| visible.contains(id.as_str()) && selected.insert(id.clone()));
        if !self
            .primary
            .as_deref()
            .is_some_and(|id| visible.contains(id))
        {
            self.primary = rows
                .iter()
                .find(|row| !row.id.is_empty())
                .map(|row| row.id.clone());
        }
        if !self
            .anchor
            .as_deref()
            .is_some_and(|id| visible.contains(id))
        {
            self.anchor.clone_from(&self.primary);
        }
        if let Some(primary) = &self.primary
            && !self.selected.contains(primary)
        {
            self.selected.push(primary.clone());
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemNavigation {
    Step,
    Jump,
}

#[derive(Serialize, Deserialize)]
pub struct SelectionChange {
    pub navigation: Option<ItemNavigation>,
}

/// Identifies the item source used to resolve a page's selection to operation targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemSourceRevision(pub u64);

#[derive(Clone, Copy)]
pub enum ItemSelectionSource {
    View,
    /// Selection captured on the client, which may still be waiting for its first rows.
    PageCommand(Option<ItemSourceRevision>),
}

#[derive(Clone)]
pub enum ResourceArgument {
    FileDirectories(Vec<String>),
    SearchNextPage(crate::SearchCursor),
}

#[derive(Clone)]
pub struct PluginInput {
    pub buffer_id: BufferId,
    pub view_id: ViewId,
    pub generation: u64,
    pub preview_debounce: Duration,
    pub preview_area: Option<crate::PreviewArea>,
    pub event: String,
    pub argument: Value,
    pub query_changes: Option<QueryChanges>,
    pub resource_argument: Option<ResourceArgument>,
    pub query: Option<zess_filter::Query>,
    pub options: Value,
    pub mode: ModeId,
    pub selection: ItemSelection,
    pub item_selection_source: ItemSelectionSource,
    pub view_selection: Option<ItemSelection>,
    pub register: Option<char>,
    pub context: PluginContext,
}

impl PluginInput {
    /// The current view selection when an event acts on an earlier selection.
    pub fn view_selection(&self) -> &ItemSelection {
        self.view_selection.as_ref().unwrap_or(&self.selection)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolSourceFingerprint(pub [u8; 16]);

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct PluginContext {
    pub workspace: String,
    pub text: Option<TextContext>,
    pub filesystem_revision: Option<u64>,
    #[serde(default)]
    pub operation_id: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TextContext {
    pub buffer_id: BufferId,
    pub path: Option<String>,
    pub version: u64,
    pub symbols: Vec<OutlineSymbol>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OutlineSymbol {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub line: usize,
    pub column: usize,
    pub depth: usize,
}

/// Determines whether an item filter accepts a workspace-rooted path operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemFilterDomain {
    Text,
    WorkspacePath,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageDataSource {
    Rows(ItemFilterDomain),
    /// Directory listings can alternate with plain rows, such as filter matches.
    DirectoryTree,
    WorkspaceFiles,
    WorktreeChanges,
}

impl Default for PageDataSource {
    fn default() -> Self {
        Self::Rows(ItemFilterDomain::Text)
    }
}

impl PageDataSource {
    pub const fn uses_file_tree(self) -> bool {
        matches!(self, Self::DirectoryTree | Self::WorkspaceFiles)
    }

    pub const fn item_filter_domain(self) -> ItemFilterDomain {
        match self {
            Self::Rows(domain) => domain,
            Self::DirectoryTree => ItemFilterDomain::Text,
            Self::WorkspaceFiles | Self::WorktreeChanges => ItemFilterDomain::WorkspacePath,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct PluginOutput {
    #[serde(default)]
    pub changed: bool,
    #[serde(skip)]
    pub watches: Option<Vec<QueryWatch>>,
    #[serde(default)]
    pub selection: Option<ItemSelection>,
    #[serde(default)]
    pub modified: Option<bool>,
    #[serde(default)]
    pub display: Option<Display>,
    /// Source revision of the item rows published with this display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_source_revision: Option<ItemSourceRevision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_tree: Option<FileTree>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_files: Option<crate::WorkspaceFileTree>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_worktree: Option<zess_git::GitWorktreeUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_search: Option<crate::SearchPageUpdate>,
    #[serde(default)]
    pub requests: Vec<HostRequest>,
    #[serde(default)]
    pub pending_operations: Vec<String>,
    #[serde(default)]
    pub completed_operations: Vec<OperationCompletion>,
    /// Error from synchronous dispatch. The host publishes the update before reporting it.
    #[serde(skip)]
    pub command_error: Option<zess_error::SharedError>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OperationCompletion {
    pub operation_id: String,
    pub result: OperationResult,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OperationResult {
    Completed,
    GitUpdated {
        scan: zess_git::GitStatusRevision,
    },
    /// The operation opened the document returned by this plugin output.
    DocumentOpened,
    Yanked {
        values: Vec<String>,
        register: char,
    },
    Failed {
        #[serde(flatten)]
        error: zess_error::ErrorReport,
    },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub enum QueryWatch {
    Directory {
        path: String,
    },
    FilePreview {
        path: String,
    },
    GitStatus,
    GitDecorations,
    GitLog,
    GitCommitFiles {
        commit: String,
    },
    GitDiffFiles {
        source: zess_git::DiffSource,
        files: Vec<zess_git::DiffTarget>,
    },
    Script {
        operation: String,
        argument: Value,
    },
}

#[derive(Clone)]
pub enum QueryChanges {
    All,
    Watched(Vec<QueryWatch>),
}
