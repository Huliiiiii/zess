use zess_git::{FileStatus, StagingStatus};
use zess_plugin::{
    CommandImplementation, FileBadges, FileTree, FileTreeDirectory, FileTreeKey, FileTreeListing,
    PageDataSource, PluginOutput, PluginRegistrar, Registry, WorkspaceFileEntry, WorkspaceFileTree,
};
use zess_protocol::{
    CommandAction, CommandTarget,
    resource::{
        CachedDirectory, PageCacheEntry, PageCacheKey, PageMetadata, ResourceCacheInvalidation,
        ResourceCacheUpdate, ResourceEvent, ResourceUpdate,
    },
};
use zess_ui::{Display, DisplayRow, tree_disclosure};

use super::fixtures::*;
use super::*;

fn install_files_commands(terminal: &mut Terminal) {
    let mut commands = Registry::<()>::default();
    commands.command(
        "tree.open",
        "Open Files",
        zess_plugin::CommandScope::Workspace,
        HostRequest::OpenBuffer {
            focus: false,
            kind: "files".into(),
            argument: json!({}),
        },
    );
    for (name, event) in [
        ("tree.expand", "right"),
        ("tree.collapse", "left"),
        ("tree.delete", "delete"),
        ("tree.open-selected", "open"),
    ] {
        commands.buffer_command(name, name, "files", event);
    }
    commands.mode("files", "filter");
    for (name, scope, mode, key) in [
        ("data.filter", "filter-list", "normal", "/"),
        ("prompt.cancel", "global", "prompt", "Esc"),
    ] {
        commands.register_action(
            name,
            name,
            zess_plugin::CommandScope::focused(&[scope]),
            CommandImplementation::Native,
        );
        commands.binding(scope, mode, &[key], name);
    }
    terminal.workbench.set_catalog(commands.binding_catalog());
}

fn publish_tree(
    terminal: &mut Terminal,
    generation: u64,
    a_child: Option<&str>,
    b_child: Option<&str>,
) {
    let mut tree = FileTree::default();
    tree.directories
        .insert(String::new(), FileTreeListing::Ready);
    let mut rows = Vec::new();
    for (path, child) in [("A", a_child), ("B", b_child)] {
        let row = DisplayRow {
            id: path.into(),
            text: format!("{}{path}", tree_disclosure(child.is_some())),
            ..Default::default()
        };
        rows.push(row);
        let listing = if let Some(child) = child {
            tree.expanded.insert(path.into());
            rows.push(DisplayRow {
                id: format!("{path}/{child}"),
                text: child.into(),
                depth: 1,
                ..Default::default()
            });
            FileTreeListing::Ready
        } else {
            FileTreeListing::Closed
        };
        tree.directories.insert(path.into(), listing);
    }
    let page_id = terminal.active_page().page_id;
    let subscription_id = terminal.workbench.pages.subscription().unwrap();
    let directories = tree
        .directory_rows(&rows)
        .into_iter()
        .map(|(key, data)| CachedDirectory {
            entry: PageCacheEntry {
                page_id,
                key: PageCacheKey::FileTreeDirectory(key),
                revision: generation + 1,
            },
            data: Some(data),
        })
        .collect();
    tree.directories
        .retain(|_, listing| *listing != FileTreeListing::Closed);
    terminal
        .workbench
        .apply_resource(
            ResourceUpdate {
                cache: ResourceCacheUpdate {
                    directories,
                    ..Default::default()
                },
                kind: zess_protocol::resource::ResourceUpdateKind::default(),
                subscription_id,
                generation,
                document_scoped: false,
                document: None,
                metadata: Some(PageMetadata {
                    data_source: zess_plugin::PageDataSource::DirectoryTree,
                    view_id: 2,
                    buffer_id: 8,
                    options: json!({}),
                }),
                output: PluginOutput {
                    display: Some(Display {
                        title: "Files".into(),
                        ..Default::default()
                    }),
                    selection: Some(single_selection("A")),
                    file_tree: Some(tree),
                    ..Default::default()
                },
            },
            &terminal.state,
        )
        .unwrap();
}

fn command(terminal: &mut Terminal, name: &str) -> Vec<Effect> {
    let mut effects = Vec::new();
    terminal
        .workbench
        .command(
            zess_plugin::CommandInvocation {
                name: name.into(),
                argument: None,
            },
            &terminal.state,
            &mut effects,
        )
        .unwrap();
    effects
}

fn generation(effects: &[Effect]) -> u64 {
    let [
        Effect::Command(CommandAction::Invoke {
            target: CommandTarget::Page { input, .. },
            ..
        }),
    ] = effects
    else {
        panic!("expected a command targeting the Files page");
    };
    input.generation
}

fn shows(terminal: &mut Terminal, text: &str) -> bool {
    terminal
        .render()
        .rows
        .iter()
        .any(|row| row_text(row).contains(text))
}

fn publish_workspace_tree(
    terminal: &mut Terminal,
    generation: u64,
    badge: Option<(FileStatus, StagingStatus)>,
) {
    let page_id = terminal.active_page().page_id;
    let subscription_id = terminal.workbench.pages.subscription().unwrap();
    let mut badges = FileBadges::default();
    if let Some((status, staging)) = badge {
        badges.insert("A/cached-child", None, status, staging);
    }
    let root = vec![
        WorkspaceFileEntry {
            path: "A".into(),
            name: "A".into(),
            directory: true,
        },
        WorkspaceFileEntry {
            path: "B".into(),
            name: "B".into(),
            directory: true,
        },
    ];
    let child = vec![WorkspaceFileEntry {
        path: "A/cached-child".into(),
        name: "cached-child".into(),
        directory: false,
    }];
    let directories = [("", root), ("A", child)]
        .into_iter()
        .map(|(path, entries)| CachedDirectory {
            entry: PageCacheEntry {
                page_id,
                key: PageCacheKey::FileTreeDirectory(FileTreeKey {
                    path: path.into(),
                    show_ignored: false,
                }),
                revision: 1,
            },
            data: badge.is_none().then_some(FileTreeDirectory {
                entries: Some(entries),
                ..Default::default()
            }),
        })
        .collect();
    terminal
        .workbench
        .apply_resource(
            ResourceUpdate {
                cache: ResourceCacheUpdate {
                    directories,
                    ..Default::default()
                },
                kind: zess_protocol::resource::ResourceUpdateKind::default(),
                subscription_id,
                generation,
                document_scoped: false,
                document: None,
                metadata: Some(PageMetadata {
                    data_source: PageDataSource::WorkspaceFiles,
                    view_id: 2,
                    buffer_id: 8,
                    options: json!({}),
                }),
                output: PluginOutput {
                    display: Some(Display {
                        title: "Files".into(),
                        ..Default::default()
                    }),
                    selection: badge.is_none().then(|| single_selection("A")),
                    workspace_files: Some(WorkspaceFileTree {
                        expanded: ["A".into()].into(),
                        directories: [
                            (String::new(), FileTreeListing::Ready),
                            ("A".into(), FileTreeListing::Ready),
                        ]
                        .into(),
                        badges: Some(badges),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
            &terminal.state,
        )
        .unwrap();
}

#[test]
fn file_tree_motions_skip_descendants_and_leave_closed_directories_closed() {
    let mut terminal = Terminal::document("source\n");
    install_files_commands(&mut terminal);
    terminal.render();
    let subscription = terminal.open_files(vec![item("A"), item("B")], vec![]);
    publish_tree(&mut terminal, 0, Some("nested"), None);
    terminal.updates(subscription);

    terminal.native("data.goto-next-sibling");
    assert_eq!(terminal.active_page().selection, single_selection("B"));
    terminal.updates(subscription);
    terminal.native("data.goto-first-child");
    assert!(terminal.updates(subscription).is_empty());
    assert_eq!(terminal.active_page().selection, single_selection("B"));
    terminal.native("data.goto-prev-sibling");
    assert_eq!(terminal.active_page().selection, single_selection("A"));
    terminal.native("data.goto-first-child");
    assert_eq!(
        terminal.active_page().selection,
        single_selection("A/nested")
    );
    terminal.native("data.goto-parent");
    assert_eq!(terminal.active_page().selection, single_selection("A"));
    assert!(shows(&mut terminal, "nested"));
}

#[test]
fn warm_workspace_file_navigation_and_filter_keep_selection_local() {
    let mut terminal = Terminal::document("source\n");
    install_files_commands(&mut terminal);
    terminal.render();
    let subscription = terminal.open_files(vec![item("A"), item("B")], vec![]);
    publish_workspace_tree(&mut terminal, 0, None);
    terminal.updates(subscription);

    assert!(command(&mut terminal, "tree.collapse").is_empty());
    assert!(!shows(&mut terminal, "cached-child"));
    assert!(command(&mut terminal, "tree.expand").is_empty());
    assert!(shows(&mut terminal, "cached-child"));
    assert!(terminal.updates(subscription).is_empty());

    terminal.native("data.move-down");
    let (event, input) = terminal.last_update(subscription);
    assert!(matches!(event, ResourceEvent::Select { .. }));
    assert_eq!(input.selection, single_selection("A/cached-child"));
    for key in ["/", ".", "/", "A", "space", "x"] {
        terminal.key(key);
    }
    assert!(!shows(&mut terminal, "cached-child"));
    terminal.key("Esc");
    assert!(shows(&mut terminal, "cached-child"));
    assert!(terminal.updates(subscription).is_empty());

    for key in ["/", ".", "/", "B"] {
        terminal.key(key);
    }
    assert!(!shows(&mut terminal, "cached-child"));
    terminal.key("space");
    terminal.key("x");
    assert!(matches!(
        terminal.updates(subscription).as_slice(),
        [(ResourceEvent::FileDirectories { paths }, _)] if paths == &["", "B"]
    ));
    terminal.key("Esc");
    assert_eq!(
        terminal.active_page().selection,
        single_selection("A/cached-child")
    );
    assert!(shows(&mut terminal, "cached-child"));
    assert!(terminal.updates(subscription).is_empty());

    assert!(matches!(
        command(&mut terminal, "tree.open-selected").as_slice(),
        [Effect::Command(CommandAction::Invoke {
            target: CommandTarget::Page { input, .. },
            ..
        })] if input.selection == single_selection("A/cached-child")
    ));

    assert!(command(&mut terminal, "tree.collapse").is_empty());
    assert!(shows(&mut terminal, "cached-child"));
    assert!(matches!(
        terminal.updates(subscription).as_slice(),
        [(ResourceEvent::Select { .. }, input)] if input.selection == single_selection("A")
    ));
}

#[test]
fn workspace_file_badges_update_without_reloading_directory_rows() {
    let mut terminal = Terminal::document("source\n");
    install_files_commands(&mut terminal);
    terminal.render();
    let subscription = terminal.open_files(vec![item("A"), item("B")], vec![]);
    publish_workspace_tree(&mut terminal, 0, None);
    terminal.native("data.move-down");
    let (_, input) = terminal.last_update(subscription);

    publish_workspace_tree(
        &mut terminal,
        input.generation,
        Some((FileStatus::Modified, StagingStatus::Unstaged)),
    );
    assert!(shows(&mut terminal, "cached-child"));
    assert!(shows(&mut terminal, "M"));
    assert_eq!(
        terminal.active_page().selection,
        single_selection("A/cached-child")
    );
    assert!(terminal.updates(subscription).is_empty());
}

#[test]
fn git_sidebar_stage_delta_repaints_the_files_badge_without_requesting_directories() {
    use zess_git::{
        GitEntry, GitLineCountPhase, GitStatusRevision, GitWorktreeSnapshot, GitWorktreeUpdate,
        TrackedChange, WorktreeEntryStatus,
    };

    let mut terminal = Terminal::document("source\n");
    install_files_commands(&mut terminal);
    terminal.render();
    let files = terminal.open_files(vec![item("A"), item("B")], vec![]);
    publish_workspace_tree(&mut terminal, 0, None);
    terminal.native("data.move-down");
    terminal.updates(files);
    let original = terminal.active_page().page_id;
    terminal.native("git.sidebar");
    let git = terminal.workbench.git.as_ref().unwrap();
    let sidebar = git.pages.subscription().unwrap();
    let CommandTarget::Page { input, .. } = git.pages.command_target(None).unwrap() else {
        panic!("the Git sidebar has its own page subscription");
    };
    let publish = |terminal: &mut Terminal, update| {
        terminal
            .workbench
            .apply_resource(
                ResourceUpdate {
                    cache: ResourceCacheUpdate::default(),
                    kind: zess_protocol::resource::ResourceUpdateKind::Page,
                    subscription_id: sidebar,
                    generation: input.generation,
                    document_scoped: false,
                    document: None,
                    metadata: Some(PageMetadata {
                        data_source: PageDataSource::WorktreeChanges,
                        view_id: 3,
                        buffer_id: 9,
                        options: json!({}),
                    }),
                    output: PluginOutput {
                        display: Some(Display::default()),
                        git_worktree: Some(update),
                        ..Default::default()
                    },
                },
                &terminal.state,
            )
            .unwrap();
    };
    let untracked = GitWorktreeSnapshot {
        workspace: terminal.state.workspace_root.clone().into(),
        worktree: terminal.state.workspace_root.clone().into(),
        scan: GitStatusRevision::next(),
        line_counts: GitLineCountPhase::Pending,
        path_warning: None,
        entries: vec![GitEntry {
            path: "A/cached-child".into(),
            original_path: None,
            status: WorktreeEntryStatus::Untracked,
            line_stats: None,
        }],
    };
    publish(
        &mut terminal,
        GitWorktreeUpdate::Snapshot(untracked.clone()),
    );
    assert!(terminal.workbench.git_sidebar_focused());
    assert!(terminal.workbench.git_project_visible());
    terminal.native("git.sidebar.open");
    assert!(terminal.workbench.active_git_project());
    terminal.native("quit");
    assert_eq!(terminal.active_page().page_id, original);
    let files = terminal.workbench.pages.subscription().unwrap();
    assert_eq!(
        terminal
            .workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .subscription(),
        Some(sidebar)
    );
    let has_added_badge = |terminal: &mut Terminal| {
        terminal.render().rows.iter().any(|row| {
            row_text(row).split_once('│').is_some_and(|(_, files)| {
                files.contains("cached-child") && files.split_whitespace().any(|word| word == "A")
            })
        })
    };
    assert!(!has_added_badge(&mut terminal));
    terminal.updates(files);

    let mut staged = untracked.clone();
    staged.scan = GitStatusRevision::next();
    staged.entries[0].status = WorktreeEntryStatus::Tracked {
        index: TrackedChange::Added,
        worktree: TrackedChange::Unmodified,
    };
    publish(
        &mut terminal,
        GitWorktreeUpdate::Delta(staged.delta_from(&untracked).unwrap()),
    );
    assert!(has_added_badge(&mut terminal));
    assert_eq!(
        terminal.active_page().selection,
        single_selection("A/cached-child")
    );
    assert!(terminal.updates(files).is_empty());
}

#[test]
fn reopening_a_directory_shows_its_cached_children_during_verification() {
    let mut terminal = Terminal::document("source\n");
    install_files_commands(&mut terminal);
    terminal.render();
    let subscription = terminal.open_files(vec![item("A"), item("B")], vec![]);
    publish_tree(&mut terminal, 0, Some("cached-child"), None);
    let collapsed = generation(&command(&mut terminal, "tree.collapse"));
    publish_tree(
        &mut terminal,
        collapsed,
        None,
        Some("other-directory-child"),
    );

    let pending = generation(&command(&mut terminal, "tree.expand"));
    assert!(shows(&mut terminal, "cached-child"));
    assert!(shows(&mut terminal, "other-directory-child"));
    assert_eq!(terminal.active_page().selection, single_selection("A"));
    terminal.native("data.move-down");
    assert_eq!(
        terminal.active_page().selection,
        single_selection("A/cached-child")
    );
    assert!(terminal.updates(subscription).is_empty());

    let mut effects = Vec::new();
    let error = terminal
        .workbench
        .command(
            zess_plugin::CommandInvocation {
                name: "tree.delete".into(),
                argument: None,
            },
            &terminal.state,
            &mut effects,
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "wait for Files to finish loading");
    assert!(effects.is_empty());

    publish_tree(
        &mut terminal,
        collapsed,
        None,
        Some("other-directory-child"),
    );
    assert!(shows(&mut terminal, "cached-child"));

    terminal.width -= 1;
    terminal.render();
    let (event, input) = terminal.last_update(subscription);
    assert!(matches!(event, ResourceEvent::Resize));
    assert!(input.generation > pending);
    assert_eq!(input.selection, single_selection("A"));
    publish_tree(
        &mut terminal,
        input.generation,
        None,
        Some("other-directory-child"),
    );
    assert!(shows(&mut terminal, "cached-child"));

    publish_tree(
        &mut terminal,
        input.generation,
        Some("revalidated-child"),
        Some("other-directory-child"),
    );
    assert!(shows(&mut terminal, "revalidated-child"));
    assert!(!shows(&mut terminal, "cached-child"));
    let (event, selection_update) = terminal.last_update(subscription);
    assert!(matches!(event, ResourceEvent::Select { .. }));
    assert_eq!(selection_update.selection, single_selection("A"));
    assert_eq!(
        generation(&command(&mut terminal, "tree.delete")),
        selection_update.generation
    );
}

#[test]
fn an_invalidated_closed_directory_waits_for_its_fresh_listing() {
    let mut terminal = Terminal::document("source\n");
    install_files_commands(&mut terminal);
    terminal.render();
    terminal.open_files(vec![item("A"), item("B")], vec![]);
    publish_tree(&mut terminal, 0, Some("invalidated-child"), None);
    let collapsed = generation(&command(&mut terminal, "tree.collapse"));
    publish_tree(&mut terminal, collapsed, None, None);
    terminal.workbench.pages.invalidate_cache(
        &[PageCacheEntry {
            page_id: terminal.active_page().page_id,
            key: PageCacheKey::FileTreeDirectory(zess_plugin::FileTreeKey {
                path: "A".into(),
                show_ignored: false,
            }),
            revision: 1,
        }],
        ResourceCacheInvalidation::Changed,
    );

    let pending = generation(&command(&mut terminal, "tree.expand"));
    assert!(!shows(&mut terminal, "invalidated-child"));
    publish_tree(&mut terminal, pending, Some("new-child"), None);
    assert!(shows(&mut terminal, "new-child"));
}

#[test]
fn returning_to_files_keeps_its_visible_tree_and_selection_while_resubscribing() {
    let mut terminal = Terminal::document("source\n");
    install_files_commands(&mut terminal);
    terminal.render();
    let first = terminal.open_files(vec![item("A"), item("B")], vec![]);
    publish_tree(&mut terminal, 0, Some("previously-shown-file"), None);
    terminal.native("data.move-down");
    let selection = single_selection("A/previously-shown-file");
    assert_eq!(terminal.active_page().selection, selection);
    let page = terminal.active_page().page_id;

    terminal.native("quit");
    command(&mut terminal, "tree.open");

    assert_eq!(terminal.active_page().page_id, page);
    assert_ne!(terminal.workbench.pages.subscription(), Some(first));
    assert!(shows(&mut terminal, "previously-shown-file"));
    assert_eq!(terminal.active_page().selection, selection);
}
