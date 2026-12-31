use super::*;
use std::time::Instant;
use std::{cell::RefCell, rc::Rc, time::Duration};
use zess_filter::Query;
use zess_git::{
    TrackedChange::{Added, Modified, Unmodified},
    WorktreeEntryStatus::Tracked,
};
use zess_plugin::{ItemSelection, PluginContext};
use zess_services::NativeServices;

pub(super) fn input() -> PluginInput {
    PluginInput {
        buffer_id: 1,
        view_id: 1,
        generation: 1,
        preview_debounce: Duration::from_secs(60),
        preview_area: None,
        event: "fs_changed".into(),
        argument: serde_json::Value::Null,
        query_changes: None,
        resource_argument: None,
        query: None,
        options: serde_json::Value::Null,
        mode: zess_plugin::ModeId::NORMAL,
        selection: ItemSelection::default(),
        view_selection: None,
        item_selection_source: zess_plugin::ItemSelectionSource::View,
        register: None,
        context: PluginContext::default(),
    }
}

fn services() -> Services {
    Rc::new(RefCell::new(
        NativeServices::new(&std::env::current_dir().unwrap()).unwrap(),
    ))
}

fn next_handle(services: &Services) -> u64 {
    services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &serde_json::Value::Null,
    )["next_handle"]
        .as_u64()
        .unwrap()
}

pub(super) fn worktree_snapshot(entries: Vec<GitEntry>) -> Arc<GitWorktreeSnapshot> {
    let root = std::env::current_dir().unwrap();
    Arc::new(GitWorktreeSnapshot {
        worktree: root.clone(),
        workspace: root,
        scan: GitStatusRevision::next(),
        line_counts: GitLineCountPhase::Complete,
        entries,
        path_warning: None,
    })
}

#[test]
fn publishing_git_line_counts_updates_files_and_totals_under_the_same_selection_revision() {
    let services = services();
    let mut git = GitSidebar::new(services.clone());
    let mut input = input();
    input.event = "render".into();
    let mut snapshot = Arc::unwrap_or_clone(worktree_snapshot(vec![GitEntry {
        path: "src/file.rs".into(),
        original_path: None,
        status: Tracked {
            index: Modified,
            worktree: Modified,
        },
        line_stats: None,
    }]));
    snapshot.line_counts = GitLineCountPhase::Pending;
    services.borrow_mut().observe_git_worktree(&snapshot);
    let pending = git.update(&input, &mut crate::TestHost).unwrap();
    let display = pending.display.unwrap();
    assert!(display.loading);
    assert!(display.rows[1].cells.is_empty());

    snapshot.line_counts = GitLineCountPhase::Complete;
    snapshot.entries[0].line_stats = Some(LineStats {
        additions: 7,
        deletions: 3,
    });
    services.borrow_mut().observe_git_worktree(&snapshot);
    let counted = git.update(&input, &mut crate::TestHost).unwrap();
    let counted_display = counted.display.unwrap();
    assert_eq!(counted.item_source_revision, pending.item_source_revision);
    assert!(!counted_display.loading);
    assert_eq!(counted_display.status["git"]["additions"], 7);
    assert_eq!(counted_display.status["git"]["deletions"], 3);
    let [directory, file] = counted_display.rows.as_slice() else {
        panic!("expected the src directory and its file");
    };
    assert!(directory.cells.is_empty());
    assert_eq!(
        file.cells
            .iter()
            .map(|cell| {
                let span = &cell.spans[0];
                (span.text.as_str(), span.style.as_str())
            })
            .collect::<Vec<_>>(),
        [("+7", "git.added"), ("-3", "git.deleted")]
    );
}

#[test]
fn changing_filter_syntax_rebuilds_rows_for_the_same_query_text() {
    let mut git = GitSidebar::new(services());
    git.models.insert(
        1,
        SidebarModel {
            list: GitList {
                result: LoadResult::Ready,
                ..GitList::default()
            },
            worktree: Some(worktree_snapshot(
                ["a.rs", "z.rs", "README"]
                    .map(|path| GitEntry {
                        path: path.into(),
                        original_path: None,
                        status: Tracked {
                            index: Unmodified,
                            worktree: Modified,
                        },
                        line_stats: None,
                    })
                    .into(),
            )),
            ..SidebarModel::default()
        },
    );
    let mut input = input();
    input.event = "filter_changed".into();
    input.selection = browser::single(Some("file:z.rs".into()));
    for (kind, expected) in [
        (
            zess_filter::QueryKind::Plain,
            &["file:a.rs", "file:z.rs"][..],
        ),
        (
            zess_filter::QueryKind::Regex,
            &["file:a.rs", "file:README", "file:z.rs"][..],
        ),
    ] {
        input.query = Some(Query {
            kind,
            text: ".".into(),
        });
        let output = git.update(&input, &mut crate::TestHost).unwrap();
        let display = output.display.unwrap();
        assert_eq!(
            display
                .rows
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            expected,
        );
        assert_eq!(output.selection, Some(input.selection.clone()));
        let selected = display
            .rows
            .iter()
            .find(|row| row.id == "file:z.rs")
            .unwrap();
        let expected_matches = if kind == zess_filter::QueryKind::Plain {
            std::slice::from_ref(&(1..2))
        } else {
            &[0..1, 1..2, 2..3, 3..4][..]
        };
        assert_eq!(selected.matches, expected_matches);
    }
}

#[test]
fn filtering_the_sidebar_preserves_the_complete_comparison_inventory() {
    let mut git = GitSidebar::new(services());
    git.models.insert(
        1,
        SidebarModel {
            list: GitList {
                result: LoadResult::Ready,
                ..GitList::default()
            },
            worktree: Some(worktree_snapshot(
                [
                    ("a.txt", Added, Modified),
                    ("z/other.txt", Modified, Unmodified),
                ]
                .map(|(path, index, worktree)| GitEntry {
                    path: path.into(),
                    original_path: None,
                    status: Tracked { index, worktree },
                    line_stats: None,
                })
                .into(),
            )),
            ..SidebarModel::default()
        },
    );
    let mut input = input();
    input.event = "filter_changed".into();
    input.query = Some(Query::default());
    let Some(GitWorktreeUpdate::Snapshot(full)) = git
        .update(&input, &mut crate::TestHost)
        .unwrap()
        .git_worktree
    else {
        panic!("the first status publication should contain the complete inventory");
    };

    input.query.as_mut().unwrap().text = "a.txt".into();
    let filtered = git.update(&input, &mut crate::TestHost).unwrap();
    let display = filtered.display.unwrap();
    assert_eq!(display.rows.len(), 1);
    assert_eq!(display.rows[0].id, "file:a.txt");
    assert_eq!(
        full.entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["a.txt", "z/other.txt"]
    );
    assert_eq!(
        filtered.item_source_revision,
        Some(ItemSourceRevision(full.scan.get()))
    );
    assert!(filtered.git_worktree.is_none());
}

#[test]
fn filesystem_notifications_reuse_the_running_file_list_query() {
    let services = services();
    let mut git = GitSidebar::new(services.clone());
    git.models.insert(
        1,
        SidebarModel {
            list: GitList {
                result: LoadResult::Ready,
                ..GitList::default()
            },
            ..SidebarModel::default()
        },
    );
    git.views.active.insert(
        (1, 1),
        GitView {
            load: Some(GitLoad {
                progress: sidebar::StatusRefresh {
                    epoch: 0,
                    comparison_paths: None,
                    comparison_scan: None,
                },
                task: Task::start(&services, QueryRequest::Status {}).unwrap(),
                generation: LoadGeneration::default(),
                published_revision: 0,
            }),
            ..GitView::default()
        },
    );
    let before = next_handle(&services);

    git.update(&input(), &mut crate::TestHost).unwrap();

    assert_eq!(next_handle(&services), before + 1);
}

#[test]
fn a_failed_file_list_keeps_its_error_visible_across_navigation() {
    let mut git = GitCommitFiles::new(services());
    let mut input = input();
    input.event = "init".into();
    input.argument = json!({"commit": "not-a-commit"});
    git.update(&input, &mut crate::TestHost).unwrap();
    input.event = "tick".into();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(git.models[&1].list.result, LoadResult::Failed(_)) {
        assert!(Instant::now() < deadline, "commit query did not finish");
        git.update(&input, &mut crate::TestHost).unwrap();
        std::thread::yield_now();
    }
    let LoadResult::Failed(error) = &git.models[&1].list.result else {
        unreachable!();
    };
    let error = format!("{error:#}");
    assert!(error.starts_with("git.commit-files:"));
    for event in ["select", "tick", "render"] {
        input.event = event.into();
        let output = git.update(&input, &mut crate::TestHost).unwrap();
        let display = output.display.unwrap();
        assert!(display.header.ends_with(&error));
        assert_eq!(display.status["error"], error);
        assert!(!display.loading);
        assert!(
            !output
                .requests
                .iter()
                .any(|request| matches!(request, HostRequest::Message { .. }))
        );
    }
}
