use std::{cell::RefCell, rc::Rc};

use anyhow::Result;
use serde_json::Value;
use zess_plugin::{CommandScope, HostRequest, HunkMotion, ModeId, ProjectDiffFoldCommand};
use zess_services::NativeServices;

use zess_plugin::{BufferPluginHandle, PluginRegistrar};

mod browser;
mod file_actions;
mod files;
mod git;
mod schedule;
mod search;

type Services = Rc<RefCell<NativeServices>>;

fn command_namespace(kind: &str) -> &str {
    match kind {
        "git-sidebar" => "git.sidebar",
        "git-history" => "git.history",
        "git-commit-files" => "git.commit-files",
        _ => kind,
    }
}

fn register_scoped_command_alias(
    registry: &mut dyn PluginRegistrar,
    kind: &str,
    action: &str,
    command: &str,
) {
    if command_namespace(kind) != kind {
        registry.command_alias(&format!("{kind}.{action}"), command);
    }
}

fn register_renamed_action(
    registry: &mut dyn PluginRegistrar,
    command: &str,
    action: &str,
    description: &str,
    scope: CommandScope,
) {
    registry.command(
        command,
        description,
        scope,
        HostRequest::Action {
            name: action.into(),
            argument: Value::Null,
        },
    );
    registry.command_alias(action, command);
}

struct ViewOptions<T>(Option<(Value, Rc<T>)>);

impl<T> Default for ViewOptions<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> ViewOptions<T> {
    fn resolve(
        &mut self,
        options: &Value,
        parse: impl FnOnce(&Value) -> Result<T>,
    ) -> Result<Rc<T>> {
        if let Some((source, parsed)) = &self.0
            && source == options
        {
            return Ok(Rc::clone(parsed));
        }

        let parsed = Rc::new(parse(options)?);
        self.0 = Some((options.clone(), Rc::clone(&parsed)));
        Ok(parsed)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Event {
    Init,
    Navigate,
    ViewCloned,
    ViewEntered,
    ViewLeaving,
    FilterChanged,
    FileDirectories,
    ModeChanged,
    Find,
    MiniBufferChanged,
    FsChanged,
    Refresh,
    Select,
    Open,
    Edit,
    EditLayer,
    Preview,
    Left,
    Right,
    Toggle,
    ToggleView,
    YankPath,
    YankAbsolutePath,
    YankName,
    YankContent,
    YankDiff,
    ToggleIgnored,
    Create,
    Rename,
    Delete,
    UndoPending,
    LayerResult,
    Save,
    Stage,
    Unstage,
    Discard,
    Ignore,
    Exclude,
    Page,
    PageChanges,
    PageHistory,
    NextPage,
    PreviousPage,
    Back,
    Unknown,
}

impl Event {
    fn parse(name: &str) -> Self {
        match name {
            "init" => Self::Init,
            "navigate" => Self::Navigate,
            "view_cloned" => Self::ViewCloned,
            "view_entered" => Self::ViewEntered,
            "view_leaving" => Self::ViewLeaving,
            "filter_changed" => Self::FilterChanged,
            "file_directories" => Self::FileDirectories,
            "mode_changed" => Self::ModeChanged,
            "find" => Self::Find,
            "minibuffer_changed" => Self::MiniBufferChanged,
            "fs_changed" => Self::FsChanged,
            "refresh" => Self::Refresh,
            "select" => Self::Select,
            "open" => Self::Open,
            "edit" => Self::Edit,
            "edit-layer" => Self::EditLayer,
            "preview" => Self::Preview,
            "left" => Self::Left,
            "right" => Self::Right,
            "toggle" => Self::Toggle,
            "toggle-view" => Self::ToggleView,
            "yank-path" => Self::YankPath,
            "yank-absolute-path" => Self::YankAbsolutePath,
            "yank-name" => Self::YankName,
            "yank-content" => Self::YankContent,
            "yank-diff" => Self::YankDiff,
            "toggle_ignored" => Self::ToggleIgnored,
            "create" => Self::Create,
            "rename" => Self::Rename,
            "delete" => Self::Delete,
            "undo_pending" => Self::UndoPending,
            "layer_result" => Self::LayerResult,
            "save" => Self::Save,
            "stage" => Self::Stage,
            "unstage" => Self::Unstage,
            "discard" => Self::Discard,
            "ignore" => Self::Ignore,
            "exclude" => Self::Exclude,
            "page" => Self::Page,
            "page-changes" => Self::PageChanges,
            "page-history" => Self::PageHistory,
            "next-page" => Self::NextPage,
            "previous-page" => Self::PreviousPage,
            "back" => Self::Back,
            _ => Self::Unknown,
        }
    }
}

pub struct BuiltinPlugins {
    files: BufferPluginHandle,
    changes: BufferPluginHandle,
    git_sidebar: BufferPluginHandle,
    history: BufferPluginHandle,
    commit_files: BufferPluginHandle,
    search: BufferPluginHandle,
}

impl BuiltinPlugins {
    pub fn new(services: Services) -> Self {
        Self {
            files: Rc::new(RefCell::new(files::Files::new(services.clone()))),
            changes: Rc::new(RefCell::new(git::Git::new(
                services.clone(),
                git::Page::Changes,
            ))),
            git_sidebar: Rc::new(RefCell::new(git::Git::new(
                services.clone(),
                git::Page::Sidebar,
            ))),
            history: Rc::new(RefCell::new(git::Git::new(
                services.clone(),
                git::Page::History,
            ))),
            commit_files: Rc::new(RefCell::new(git::Git::new(
                services.clone(),
                git::Page::CommitFiles,
            ))),
            search: Rc::new(RefCell::new(search::Search::new(services))),
        }
    }

    pub fn register(&self, registry: &mut dyn PluginRegistrar) {
        search::register(registry, &self.search);
        self.register_browsers(registry);
        Self::register_git_sidebar(registry);
        Self::register_project_diff(registry);
        Self::register_browser_commands(registry);
        Self::register_git_pages(registry);
        Self::register_git_diff(registry);
        Self::register_git_mutation_keys(registry);
        Self::register_diff_navigation(registry);
    }

    fn register_browsers(&self, registry: &mut dyn PluginRegistrar) {
        registry.view_defaults(
            "files",
            [
                (
                    "double-click-command".into(),
                    serde_json::json!("files.toggle"),
                ),
                ("git-status".into(), serde_json::json!(true)),
                ("preview-wrap".into(), serde_json::json!(true)),
                ("default-yank-register".into(), serde_json::json!("+")),
            ]
            .into_iter()
            .collect(),
        );
        for kind in [
            "git",
            "git-history",
            "git-commit-files",
            "diff",
            "preview",
            "directory",
        ] {
            let mut defaults = [("header-style".into(), serde_json::json!(""))]
                .into_iter()
                .collect::<serde_json::Map<_, _>>();
            if matches!(kind, "git" | "git-commit-files") {
                defaults.insert("git-view".into(), serde_json::json!("tree"));
                defaults.insert("stats-alignment".into(), serde_json::json!("all"));
                defaults.insert("default-yank-register".into(), serde_json::json!("+"));
            }
            registry.view_defaults(kind, defaults);
        }
        for (scope, label) in [
            ("files", "Files"),
            ("files.find", "Find files"),
            ("git", "Git changes"),
            ("git-sidebar", "Git sidebar"),
            ("git-history", "Git history"),
            ("git-commit-files", "Git commit files"),
            ("git-diff", "Git diff"),
            ("git-diff-editor", "Git Diff Editor"),
            ("git-diff-layout", "Git comparison layout"),
            ("git-project-diff", "Project Diff"),
            ("git-project-symbols", "Project Diff symbols"),
            ("git-commit-preview", "Historical file preview"),
            ("git-history-preview", "Commit preview"),
        ] {
            registry.scope(scope, label);
        }
        for (kind, backend) in [
            ("files", &self.files),
            ("git", &self.changes),
            ("git-sidebar", &self.git_sidebar),
            ("git-history", &self.history),
            ("git-commit-files", &self.commit_files),
        ] {
            registry.buffer(kind, backend.clone());
            registry.mode_id(kind, ModeId::FILTER);
            browser::register(registry, kind);
        }
        for kind in ["files", "git"] {
            browser::register_file_actions(
                registry,
                kind,
                "Open source file",
                "Edit file in a temporary fullscreen layer",
            );
        }
        browser::register_file_actions(
            registry,
            "git-commit-files",
            "Open historical file",
            "Read historical file in a temporary fullscreen layer",
        );
    }

    fn register_git_sidebar(registry: &mut dyn PluginRegistrar) {
        registry.command(
            "git.sidebar",
            "Toggle Git sidebar",
            CommandScope::Workspace,
            HostRequest::Action {
                name: "git.sidebar".into(),
                argument: serde_json::Value::Null,
            },
        );
        registry.command(
            "git.diff",
            "Show Git comparison",
            CommandScope::Workspace,
            HostRequest::Action {
                name: "git.diff".into(),
                argument: serde_json::Value::Null,
            },
        );
        browser::register_buffer_command(
            registry,
            "git-sidebar",
            "toggle-layout",
            "Toggle tree / flat view",
        );
        for (event, description, key) in [
            ("left", "Collapse / parent directory", "h"),
            ("right", "Expand / child directory", "l"),
        ] {
            browser::bind_event(registry, "git-sidebar", event, description, &[key]);
        }
        for (event, description, scope) in [
            (
                "stage",
                "Stage whole files from disk",
                "git-sidebar-unstaged",
            ),
            ("unstage", "Unstage whole files", "git-sidebar-staged"),
            (
                "discard",
                "Discard working changes in selected files",
                "git-sidebar-unstaged",
            ),
        ] {
            let command = format!("git.sidebar.{event}");
            registry.scoped_buffer_command(
                &command,
                description,
                CommandScope::focused(&[scope]),
                "git-sidebar",
                event,
            );
            register_scoped_command_alias(registry, "git-sidebar", event, &command);
        }
        registry.view_defaults(
            "git-sidebar",
            [(
                "double-click-command".into(),
                serde_json::json!("git.sidebar.open"),
            )]
            .into_iter()
            .collect(),
        );
        registry.command(
            "git.sidebar.history",
            "Browse Git history",
            CommandScope::focused(&["git-sidebar"]),
            HostRequest::OpenBuffer {
                focus: true,
                kind: "git-history".into(),
                argument: serde_json::json!({}),
            },
        );
        registry.command_alias("git-sidebar.history", "git.sidebar.history");
        register_renamed_action(
            registry,
            "git.sidebar.open",
            "git-sidebar.open",
            "Focus selected file in the Project Diff",
            CommandScope::focused(&["git-sidebar"]),
        );
        register_renamed_action(
            registry,
            "git.sidebar.focus-editor",
            "git-sidebar.focus-editor",
            "Focus editor",
            CommandScope::focused(&["git-sidebar"]),
        );
    }

    fn register_project_diff(registry: &mut dyn PluginRegistrar) {
        for (command, action, description, scope) in [
            (
                "git.project-diff.symbols",
                "git-project-symbols",
                "Find symbols in Project Diff",
                CommandScope::focused(&["git-sidebar", "git-project-diff"]),
            ),
            (
                "git.project-diff.symbols.open",
                "git-project-symbols.open",
                "Go to symbol",
                CommandScope::focused(&["git-project-symbols"]),
            ),
            (
                "git.project-diff.symbols.close",
                "git-project-symbols.close",
                "Close Project Diff symbols",
                CommandScope::focused(&["git-project-symbols"]),
            ),
        ] {
            register_renamed_action(registry, command, action, description, scope);
        }
        for fold in ProjectDiffFoldCommand::ALL {
            let command = fold.command_id();
            register_renamed_action(
                registry,
                &command,
                &fold.action_id(),
                fold.description(),
                CommandScope::focused(&["git-project-diff"]),
            );
            registry.binding("git-project-diff", "normal", &fold.keys(), &command);
        }
        for mode in ["normal", "select"] {
            registry.binding("git-sidebar", mode, &["space", "s"], "outline");
            registry.binding(
                "git-project-symbols",
                mode,
                &["Esc"],
                "git.project-diff.symbols.close",
            );
            registry.binding("git-sidebar", mode, &["H"], "git.sidebar.history");
            for scope in [
                "git-gutter",
                "diff",
                "diff-text",
                "git-diff-editor",
                "git-sidebar",
            ] {
                for motion in HunkMotion::ALL {
                    registry.binding(scope, mode, &motion.keys(), motion.id());
                }
            }
        }
        registry.buffer("git-gutter", Rc::new(RefCell::new(git::Gutter)));
        registry.scope("git-gutter", "Git gutter");
        register_renamed_action(
            registry,
            "git.sidebar.focus",
            "git.sidebar-focus",
            "Focus Git sidebar",
            CommandScope::Workspace,
        );
    }

    fn register_browser_commands(registry: &mut dyn PluginRegistrar) {
        registry.command(
            "files",
            "Open file tree",
            CommandScope::Workspace,
            HostRequest::OpenBuffer {
                focus: false,
                kind: "files".into(),
                argument: serde_json::json!({}),
            },
        );
        for (event, description, keys) in [
            ("open", "Open selected file", vec!["Enter"]),
            ("left", "Collapse / parent directory", vec!["h"]),
            ("right", "Expand directory", vec!["l"]),
            ("create", "Create file / directory", vec!["a"]),
            ("create", "Create file / directory", vec!["i"]),
            ("rename", "Rename selection", vec!["r"]),
            ("delete", "Mark selection for deletion", vec!["d"]),
            ("undo_pending", "Undo pending operations", vec!["u"]),
        ] {
            browser::bind_event(registry, "files", event, description, &keys);
        }
        registry.mode("files", "find");
        registry.buffer_command(
            "files.toggle",
            "Expand / collapse directory",
            "files",
            "toggle",
        );
        browser::bind_event(registry, "files", "find", "Find files recursively", &["f"]);
        for (key, command) in [
            ("Tab", "data.move-down"),
            ("S-Tab", "data.move-up"),
            ("Down", "data.move-down"),
            ("Up", "data.move-up"),
            ("C-n", "data.move-down"),
            ("C-p", "data.move-up"),
        ] {
            registry.binding("files.find", "prompt", &[key], command);
        }
        registry.buffer_command(
            "files.toggle_ignored",
            "Show / hide ignored paths",
            "files",
            "toggle_ignored",
        );
    }

    fn register_git_pages(registry: &mut dyn PluginRegistrar) {
        for (source, description) in [
            (git::Page::Changes, "Read diff"),
            (git::Page::History, "Browse commit files"),
            (git::Page::CommitFiles, "Read historical diff"),
        ] {
            let kind = source.kind();
            for (direction, key) in [("previous", "["), ("next", "]")] {
                let action = format!("page-{direction}");
                let command = format!("{}.{action}", command_namespace(kind));
                registry.command(
                    &command,
                    "Switch Git page",
                    CommandScope::buffer(kind),
                    source.tab_request(source.other_tab()),
                );
                register_scoped_command_alias(registry, kind, &action, &command);
                for mode in ["normal", "select"] {
                    registry.binding(kind, mode, &["C-w", key], &command);
                }
            }
            for (page, key, description) in [
                (git::Page::Changes, "1", "Browse changes"),
                (git::Page::History, "2", "Browse history"),
            ] {
                let action = page.tab_action();
                let command = source.tab_command(page);
                registry.command(
                    &command,
                    description,
                    CommandScope::buffer(kind),
                    source.tab_request(page),
                );
                register_scoped_command_alias(registry, kind, action, &command);
                for mode in ["normal", "select"] {
                    registry.binding(kind, mode, &["C-w", key], &command);
                }
            }
            browser::bind_event(registry, kind, "open", description, &["Enter"]);
        }
        for (event, description, keys) in [
            ("stage", "Stage whole files / directories", &["s"][..]),
            ("unstage", "Unstage whole files / directories", &["u"][..]),
            (
                "discard",
                "Discard working changes in files / directories",
                &["d"][..],
            ),
            ("ignore", "Ignore in .gitignore (shared)", &["i", "g"][..]),
            ("exclude", "Ignore in info/exclude (local)", &["i", "l"][..]),
        ] {
            browser::bind_event(registry, "git", event, description, keys);
        }
        let back = browser::register_buffer_command(
            registry,
            "git-commit-files",
            "back",
            "Return to commits",
        );
        registry.binding("git-commit-files", "normal", &["Esc"], &back);
        registry.scoped_buffer_command(
            "git.files.toggle-layout",
            "Toggle tree / flat view",
            CommandScope::Buffer(vec!["git".into(), "git-sidebar".into()]),
            "git",
            "toggle-view",
        );
        registry.command_alias("git.toggle-view", "git.files.toggle-layout");
        registry.buffer_command(
            "git.commit-files.toggle-layout",
            "Toggle tree / flat view",
            "git-commit-files",
            "toggle-view",
        );
        registry.command_alias(
            "git-commit-files.toggle-view",
            "git.commit-files.toggle-layout",
        );
        for kind in ["git", "git-commit-files"] {
            browser::bind_event(
                registry,
                kind,
                "left",
                "Collapse / parent directory",
                &["h"],
            );
            browser::bind_event(registry, kind, "right", "Expand / child directory", &["l"]);
        }
    }

    fn register_git_diff_layout(registry: &mut dyn PluginRegistrar) {
        let scopes = &["git-diff-layout"];
        register_renamed_action(
            registry,
            "git.diff.layout.toggle",
            "git-diff.toggle-layout",
            "Switch Git comparison layout",
            CommandScope::focused(scopes),
        );
        registry.command_alias("git.diff-layout", "git.diff.layout.toggle");
        for (command, description) in [
            ("git.diff.layout.split", "Show Git comparison side by side"),
            (
                "git.diff.layout.unified",
                "Show Git comparison in a single column",
            ),
        ] {
            registry.command(
                command,
                description,
                CommandScope::focused(scopes),
                HostRequest::Action {
                    name: command.into(),
                    argument: Value::Null,
                },
            );
        }
        for mode in ["normal", "select"] {
            registry.binding(
                "git-diff-layout",
                mode,
                &["space", "g", "s"],
                "git.diff.layout.split",
            );
            registry.binding(
                "git-diff-layout",
                mode,
                &["space", "g", "v"],
                "git.diff.layout.toggle",
            );
        }
    }

    fn register_git_diff(registry: &mut dyn PluginRegistrar) {
        for mode in ["normal", "select"] {
            for scope in ["git-diff", "git-diff-editor"] {
                registry.binding(scope, mode, &["}"], HunkMotion::Next.id());
                registry.binding(scope, mode, &["{"], HunkMotion::Previous.id());
            }
        }
        Self::register_git_diff_layout(registry);
        for (command, action, description, scopes) in [
            (
                "git.diff.stage-hunk",
                "git-diff.stage-hunk",
                "Stage Git hunk",
                &[
                    "git-hunk-unstaged",
                    "git-hunk-deleted-file",
                    "git-preview-unstaged",
                ][..],
            ),
            (
                "git.diff.unstage-hunk",
                "git-diff.unstage-hunk",
                "Unstage Git hunk",
                &["git-hunk-staged", "git-preview-staged"],
            ),
            (
                "git.diff.restore-hunk",
                "git-diff.restore-hunk",
                "Restore Git hunk",
                &["git-hunk-unstaged"],
            ),
        ] {
            register_renamed_action(
                registry,
                command,
                action,
                description,
                CommandScope::focused(scopes),
            );
        }
        registry.command(
            "git.diff.restore-deleted-file",
            "Recreate deleted file on disk from the Index",
            CommandScope::focused(&["git-hunk-deleted-file"]),
            HostRequest::Action {
                name: "git-diff.restore-hunk".into(),
                argument: Value::Null,
            },
        );
        register_renamed_action(
            registry,
            "git.diff.show-staged",
            "git-diff.show-staged",
            "Toggle staged comparison for the current file",
            CommandScope::focused(&["git-project-diff", "git-sidebar"]),
        );
        register_renamed_action(
            registry,
            "git.diff.show-unstaged",
            "git-diff.show-unstaged",
            "Toggle working comparison for the current file",
            CommandScope::focused(&["git-project-diff", "git-sidebar"]),
        );
    }

    fn register_git_mutation_keys(registry: &mut dyn PluginRegistrar) {
        for (scope, label, bindings) in [
            (
                "git-sidebar-unstaged",
                "Unstaged files",
                &[("a", "git.sidebar.stage"), ("r", "git.sidebar.discard")][..],
            ),
            (
                "git-sidebar-staged",
                "Staged files",
                &[("u", "git.sidebar.unstage")],
            ),
            (
                "git-selection-unstaged",
                "Selected unstaged changes",
                &[("a", "diff.apply-selection")],
            ),
            (
                "git-selection-staged",
                "Selected staged changes",
                &[("u", "diff.apply-selection")],
            ),
            (
                "git-preview-unstaged",
                "Unstaged preview hunk",
                &[("a", "git.diff.stage-hunk")],
            ),
            (
                "git-preview-staged",
                "Staged preview hunk",
                &[("u", "git.diff.unstage-hunk")],
            ),
            (
                "git-hunk-unstaged",
                "Unstaged hunk",
                &[("a", "git.diff.stage-hunk"), ("r", "git.diff.restore-hunk")],
            ),
            (
                "git-hunk-deleted-file",
                "Deleted file",
                &[
                    ("a", "git.diff.stage-hunk"),
                    ("r", "git.diff.restore-deleted-file"),
                ],
            ),
            (
                "git-hunk-staged",
                "Staged hunk",
                &[("u", "git.diff.unstage-hunk")],
            ),
            (
                "git-hunk-overlap",
                "Overlapping staged and working changes",
                &[],
            ),
        ] {
            registry.scope(scope, label);
            for mode in ["normal", "select"] {
                for &(key, command) in bindings {
                    registry.binding(scope, mode, &["space", "g", key], command);
                }
            }
        }
    }

    fn register_diff_navigation(registry: &mut dyn PluginRegistrar) {
        registry.binding(
            "git-diff-editor",
            "normal",
            &["g", "space"],
            "preview.open-source",
        );
        for (keys, command) in [
            (vec!["/"], "diff.search-forward"),
            (vec!["?"], "diff.search-backward"),
            (vec!["n"], "diff.search-next"),
            (vec!["N"], "diff.search-previous"),
            (vec!["j"], "diff.move-next"),
            (vec!["l"], "diff.move-next"),
            (vec!["k"], "diff.move-previous"),
            (vec!["h"], "diff.move-previous"),
            (vec!["g", "g"], "diff.goto-first"),
            (vec!["g", "e"], "diff.goto-last"),
            (vec!["C-d"], "diff.page-half-down"),
            (vec!["C-u"], "diff.page-half-up"),
            (vec!["e"], "diff.edit-source"),
            (vec!["g", "space"], "preview.open-source"),
            (vec!["}"], HunkMotion::Next.id()),
            (vec!["{"], HunkMotion::Previous.id()),
            (vec!["Esc"], "diff.cancel-range-selection"),
        ] {
            registry.binding("diff", "normal", &keys, command);
        }
        registry.binding("git-history-preview", "normal", &["Esc"], "preview.return");
    }
}
