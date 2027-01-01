mod identity;
pub use identity::{BufferKindId, BufferKindName, IdentityRegistry, KeyScopeId, ModeId};

mod command;
pub use command::{
    CommandCatalog, CommandContext, CommandImplementation, CommandInfo, CommandInvocation,
    CommandLineEntry, CommandScope, CommandSurface, ConfirmableAction,
};

pub mod command_menu;

mod keymap;
pub use keymap::{KeyResolution, KeySequence, KeyState, Keymap, ResolvedBinding};

mod bindings;
pub use bindings::{
    BindingCatalog, BindingCommand, FILTER_LIST_KEY_SCOPE, ITEM_FILTER_MODE, WhichKeyOptions,
};

mod confirmation;
pub use confirmation::{CONFIRMATION_KEY_SCOPE, ConfirmationAction, ConfirmationKeys};

mod registry;
pub use registry::{ApiHandler, BufferBackend, ModeRegistration, Plugin, Registry, merge_options};

mod buffer;
pub use buffer::{
    ItemFilterDomain, ItemNavigation, ItemSelection, ItemSelectionSource, ItemSourceRevision,
    OperationCompletion, OperationResult, OutlineSymbol, PageDataSource, PluginContext,
    PluginInput, PluginOutput, QueryChanges, QueryWatch, ResourceArgument, SelectionChange,
    SymbolSourceFingerprint, TextContext,
};

mod multi_buffer;
pub use multi_buffer::{DocumentContent, MultiBuffer, MultiBufferPosition};

mod project_edits;
pub use project_edits::ProjectEditsCommand;

mod restart;
pub use restart::RestartTarget;

mod outline;
pub use outline::{OUTLINE, OutlineAction, outline_rows, outline_rows_with_paths};

mod file_tree;
pub use file_tree::{
    FileBadge, FileBadges, FileEdit, FileTree, FileTreeDirectory, FileTreeKey, FileTreeListing,
    FileTreeRow, PathFilter, WorkspaceFileEntry, WorkspaceFileTree, compare_file_paths,
    file_tree_parent, project_match_ranges, set_file_tree_expanded, workspace_file_row,
    write_workspace_file_row,
};

pub mod git_tree;

mod source;
pub use source::{IndexRepresentation, SelectedLines, SourceRevision};

pub mod review;

mod results;
pub use results::{PositionEncoding, ReferenceLocation, ResultCursor, ResultLocations};
mod workspace_search;
pub use workspace_search::{
    RESULT_PAGE_BYTES, RESULT_PAGE_FILES, RESULT_PAGE_RANGES, SearchCursor, SearchMatch,
    SearchPage, SearchPageUpdate,
};

mod host;
pub use host::{
    FileSnapshot, HostRequest, MiniBufferMode, Navigation, PageNavigationSource, PreviewArea,
    PreviewContent, PreviewLayout, PreviewPane, SessionRequest, SnapshotId, SnapshotPresentation,
    validate_register_write,
};

mod data;
pub use data::{DataCommand, TreeMotion};

mod stack;
pub use stack::{RowRange, StackCommand};

mod layout;
pub use layout::{Direction, GitLayoutOptions, PaneCommand, Placement};

mod options;
pub use options::{
    Configuration, DEFAULT_PREVIEW_DEBOUNCE, DEFAULT_WRAP_INDICATOR, DirectoryPage, EditorOptions,
    LineNumberStyle, OnClientExit, text_inlay_hints, text_soft_wrap, text_wrap_indicator,
};

mod status;
pub use status::{
    DEFAULT_STATUS_FORMATS, StatusConfig, StatusContent, StatusContext, StatusElement,
    StatusLayout, StatusLine, StatusPosition, default_status_text, format_mode_label,
    status_format_template, validate_status_formats,
};

mod count;
pub use count::CommandCount;

mod fold;
pub use fold::ProjectDiffFoldCommand;

mod hunk;
pub use hunk::HunkMotion;

mod diff_selection;
pub use diff_selection::{DiffEdge, DiffSelectionCommand};

pub type BufferId = u64;
pub type ViewId = u64;

use std::{cell::RefCell, rc::Rc};

use anyhow::Result;

/// Session operations whose result a native plugin needs during an update.
pub trait PluginHost {
    /// Saves the modified document at a workspace-relative path if it is open.
    /// An open document must have an existing file in the workspace.
    fn save_workspace_document(&mut self, path: &str) -> Result<()>;
}

/// A buffer backend owns its model and view-local plugin state. The host owns
/// selection, layout and rendering, for both native and scripted backends.
pub trait BufferPlugin {
    fn page_data_source(&self) -> PageDataSource {
        PageDataSource::default()
    }

    /// A refresh rebuilds the page's cacheable rows and preview for the current input.
    fn rebuilds_page_projection(&self) -> bool {
        false
    }

    fn validate_view_options(&self, _options: &serde_json::Value) -> Result<()> {
        Ok(())
    }

    fn update(&mut self, input: &PluginInput, host: &mut dyn PluginHost) -> Result<PluginOutput>;

    fn poll_operations(&mut self) -> Vec<PluginOutput> {
        Vec::new()
    }

    fn remove_view(&mut self, _view: ViewId) {}

    fn remove_buffer_view(&mut self, _buffer: BufferId, _view: ViewId) {}

    fn remove_buffer(&mut self, _buffer: BufferId) {}
}

pub type BufferPluginHandle = Rc<RefCell<dyn BufferPlugin>>;

pub type CliHandler = Rc<dyn Fn(&[String], Option<&str>) -> Result<serde_json::Value>>;
pub type NativeApiHandler = Rc<dyn Fn(serde_json::Value) -> Result<serde_json::Value>>;

pub trait PluginRegistrar {
    /// Exposes this namespace to external callers through `zess session call`.
    fn register_cli(&mut self, namespace: &str, handler: CliHandler);
    /// Exposes a structured operation to scripts in this editor session.
    fn register_native_api(&mut self, name: &str, handler: NativeApiHandler);
    fn register_plugin(&mut self, namespace: &str) -> Result<Plugin>;
    fn register_api(
        &mut self,
        plugin: &Plugin,
        member: &str,
        handler: NativeApiHandler,
    ) -> Result<()>;
    fn buffer(&mut self, kind: &str, backend: BufferPluginHandle);
    fn view_defaults(&mut self, kind: &str, options: serde_json::Map<String, serde_json::Value>);
    fn scope(&mut self, id: &str, label: &str);

    /// Registers an action for key bindings without adding a command-line entry.
    fn register_action(
        &mut self,
        id: &str,
        description: &str,
        scope: CommandScope,
        request: HostRequest,
    );

    fn register_confirmation(&mut self, action: ConfirmableAction);

    /// Exposes a previously registered action as `:<name>`.
    fn register_command(&mut self, id: &str, name: &str);

    /// Registers an action and a command with the same name.
    fn command(
        &mut self,
        name: &str,
        description: &str,
        scope: CommandScope,
        request: HostRequest,
    ) {
        self.register_action(name, description, scope, request);
        self.register_command(name, name);
    }

    fn command_alias(&mut self, alias: &str, name: &str);
    fn scoped_buffer_command(
        &mut self,
        name: &str,
        description: &str,
        scope: CommandScope,
        kind: &str,
        event: &str,
    );
    fn buffer_command(&mut self, name: &str, description: &str, kind: &str, event: &str) {
        self.scoped_buffer_command(name, description, CommandScope::buffer(kind), kind, event);
    }
    fn binding(&mut self, scope: &str, mode: &str, keys: &[&str], command: &str) {
        let sequence = keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>();
        self.bind_sequence(scope, mode, sequence.into(), command);
    }
    fn bind_sequence(&mut self, scope: &str, mode: &str, sequence: KeySequence, command: &str);
    fn mode(&mut self, kind: &str, name: &str);
    fn mode_id(&mut self, kind: &str, mode: ModeId);
}
