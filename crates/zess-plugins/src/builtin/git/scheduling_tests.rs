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
        NativeServices::new(std::env::current_dir().unwrap()).unwrap(),
    ))
}

fn next_handle(services: &Services) -> u64 {
    services
        .borrow_mut()
        .call("service.stats", serde_json::Value::Null)["next_handle"]
        .as_u64()
        .unwrap()
}

#[test]
fn changing_filter_syntax_rebuilds_rows_for_the_same_query_text() {
    let mut git = Git::new(services(), Page::Changes);
    git.models.insert(
        1,
        Model {
            result: LoadResult::Ready,
            entries: ["a.rs", "z.rs", "README"]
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
            ..Model::default()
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
        let output = git.update(&input).unwrap();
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
    let mut git = Git::new(services(), Page::Sidebar);
    git.models.insert(
        1,
        Model {
            result: LoadResult::Ready,
            entries: [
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
            ..Model::default()
        },
    );
    let mut input = input();
    input.event = "filter_changed".into();
    input.options = json!({"git-view": "tree"});
    input.query = Some(Query::default());
    let full = git.update(&input).unwrap().display.unwrap();

    input.query.as_mut().unwrap().text = "a.txt".into();
    let filtered = git.update(&input).unwrap().display.unwrap();
    assert_eq!(filtered.rows.len(), 1);
    assert_eq!(filtered.rows[0].id, "file:a.txt");
    let a = json!({"path": "a.txt", "original_path": null});
    let z = json!({"path": "z/other.txt", "original_path": null});
    assert_eq!(
        filtered.status_data,
        json!({"targets": [z, a], "staged": [z, a], "unstaged": [a]}),
    );
    assert_eq!(filtered.status_data, full.status_data);
}

#[test]
fn filesystem_notifications_reuse_the_running_file_list_query() {
    let services = services();
    let mut git = Git::new(services.clone(), Page::Changes);
    git.models.insert(
        1,
        Model {
            result: LoadResult::Ready,
            ..Model::default()
        },
    );
    git.views.insert(
        (1, 1),
        GitView {
            load: Some(GitLoad {
                epoch: 0,
                task: Task::start(&services, QueryRequest::Status {}).unwrap(),
                generation: 0,
                published_revision: 0,
                comparison_paths: None,
            }),
            ..GitView::default()
        },
    );
    let before = next_handle(&services);

    git.update(&input()).unwrap();

    assert_eq!(next_handle(&services), before + 1);
}

#[test]
fn a_failed_file_list_keeps_its_error_visible_across_navigation() {
    let mut git = Git::new(services(), Page::CommitFiles);
    let mut input = input();
    input.event = "init".into();
    input.argument = json!({"commit": "not-a-commit"});
    git.update(&input).unwrap();
    input.event = "tick".into();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(git.models[&1].result, LoadResult::Failed(_)) {
        assert!(Instant::now() < deadline, "commit query did not finish");
        git.update(&input).unwrap();
        std::thread::yield_now();
    }
    let LoadResult::Failed(error) = &git.models[&1].result else {
        unreachable!();
    };
    let error = format!("{error:#}");
    assert!(error.starts_with("git.commit-files:"));
    for event in ["select", "tick", "render"] {
        input.event = event.into();
        let output = git.update(&input).unwrap();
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
