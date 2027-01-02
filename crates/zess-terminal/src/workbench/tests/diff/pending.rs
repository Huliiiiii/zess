use std::time::{Duration, Instant};

use zess_git::mutation::FileMutation;
use zess_protocol::{CommandOutcome, RequestId};

use super::*;

fn register_file_commands(workbench: &mut Workbench) {
    let mut registry = Registry::<()>::default();
    registry.buffer_command("git.sidebar.stage", "Stage", "git-sidebar", "stage");
    registry.buffer_command("git.sidebar.unstage", "Unstage", "git-sidebar", "unstage");
    workbench.set_catalog(registry.binding_catalog());
}

fn wait_for_prediction(workbench: &mut Workbench, buffer: u64) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while workbench.documents.optimistic_index(buffer).is_none() {
        assert!(Instant::now() < deadline, "expected an index prediction");
        workbench.poll_syntax();
        std::thread::yield_now();
    }
}

fn file_command(workbench: &Workbench, name: &str) -> CommandAction {
    CommandAction::Invoke {
        document: None,
        target: workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .command_target(None)
            .unwrap(),
        name: name.into(),
        argument: Value::Null,
    }
}

fn sidebar_row(frame: &Frame) -> String {
    let (_, row) = hit(frame, "alpha.txt");
    frame.rows[usize::from(row)]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect()
}

fn check_sidebar(frame: &Frame, status: &str) {
    let row = sidebar_row(frame);
    assert!(row.contains(&format!("{status} alpha.txt")), "{row:?}");
}

#[test]
fn staging_the_last_worktree_hunk_keeps_a_dim_marker_without_a_worktree_action() {
    for (index, pending_style) in [
        ("original\n", "diff.added.gutter.staged"),
        ("already staged\n", "diff.added.gutter"),
    ] {
        let (mut workbench, state, pane) = workbench_with_a_modified_document();
        workbench.render(&state, 100, 18).unwrap();
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let path = &read.3.path;
        let head = "original\n";
        let mut baseline = index_snapshot(path, "initial", index);
        baseline.staged = Some(zess_git::StagedLines::compare(head, index));
        publish_comparison(
            &mut workbench,
            &state,
            &read,
            pane.buffer_id,
            GitComparison::Unstaged {
                target: read.3.clone(),
                baseline,
            },
        );
        wait_for_file_gutter(&mut workbench, &state, pane);
        assert!(workbench.git_cursor_hunk(&state).is_some());
        command(&mut workbench, &state, "git.diff.stage-hunk");
        let [
            DocumentRequest::Stage {
                buffer_id,
                sequence,
                version,
                ..
            },
        ] = workbench.documents.requests()[..]
        else {
            panic!("expected a stage request");
        };
        wait_for_prediction(&mut workbench, buffer_id);
        let check = |workbench: &mut Workbench, expected: &str| {
            let frame = workbench.render(&state, 100, 18).unwrap();
            let (_, row) = hit(&frame, "worktree");
            assert_eq!(span_at(&frame, 0, row).style, expected);
            assert!(workbench.git_cursor_hunk(&state).is_none());
        };
        check(&mut workbench, pending_style);

        let mut snapshot = index_snapshot(path, "written", "worktree\n");
        snapshot.staged = Some(zess_git::StagedLines::compare(head, &snapshot.text));
        workbench
            .apply_document(
                DocumentEvent::Staged {
                    buffer_id,
                    sequence,
                    version,
                    snapshot,
                    git_worktree: Ok(git_stage_update(
                        git_worktree_snapshot(&state, &[path], &[path], &[]),
                        None,
                    )),
                },
                &state,
            )
            .unwrap();
        check(&mut workbench, "diff.added.gutter.staged");
    }
}

#[test]
fn an_edit_conflict_releases_the_queued_document_stage() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 7, "old\n", "new\n");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let pane = workbench.active_pane().unwrap();
    workbench
        .documents
        .paste(7, pane.view_id, "local ")
        .unwrap();
    let [DocumentRequest::Edit { sequence, .. }] = workbench.documents.requests()[..] else {
        panic!("the local edit should precede staging");
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while workbench.git_cursor_hunk(&state).is_none() {
        assert!(Instant::now() < deadline);
        workbench.poll_git_comparison();
        std::thread::yield_now();
    }
    command(&mut workbench, &state, "diff.apply-selection");
    wait_for_prediction(&mut workbench, 7);
    check_sidebar(&workbench.render(&state, 100, 18).unwrap(), "M ");

    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 7,
                version: 3,
                text: "remote\n".into(),
                modified: true,
                language: None,
                path: None,
                readonly: false,
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    let effects = workbench
        .apply_document(
            DocumentEvent::Applied {
                buffer_id: 7,
                sequence,
                version: 2,
                modified: true,
            },
            &state,
        )
        .unwrap();
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::IndexWriteFailed))
    );
    workbench.documents.resolve(7, false).unwrap();
    check_sidebar(&workbench.render(&state, 100, 18).unwrap(), " M");
    assert!(
        workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .git_sidebar_selection_has_changes(DiffSide::Unstaged)
    );
}

#[test]
fn staging_an_already_staged_sidebar_file_wraps_to_the_first_unstaged_file_without_writing() {
    let (mut workbench, state) = browser();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["a/first", "b/second", "c/last"];
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &files, &files[1..], &files[..1]),
        &[],
    );
    let mut registry = Registry::<()>::default();
    registry.buffer_command("git.sidebar.stage", "Stage", "git-sidebar", "stage");
    registry.binding(
        "git-sidebar-unstaged",
        "normal",
        &["a"],
        "git.sidebar.stage",
    );
    workbench.set_catalog(registry.binding_catalog());
    workbench
        .git
        .as_mut()
        .unwrap()
        .pages
        .select_git_sidebar_item("file:c/last");

    let effects = workbench.key("a", &state, 100).unwrap();
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Command(_)))
    );
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:a/first")
    );
}

#[test]
fn staging_a_collapsed_directory_predicts_its_files_and_targets_the_next_unstaged_file() {
    use crate::client_commands::OperationCompletion;

    let (mut workbench, state) = open_project_diff_for(&["dir/a", "dir/nested/b", "dir2/c", "z"]);
    let mut registry = Registry::<()>::default();
    registry.buffer_command("git.sidebar.stage", "Stage", "git-sidebar", "stage");
    registry.binding(
        "git-sidebar-unstaged",
        "normal",
        &["space", "g", "a"],
        "git.sidebar.stage",
    );
    workbench.set_catalog(registry.binding_catalog());
    let pages = &mut workbench.git.as_mut().unwrap().pages;
    pages.select_git_sidebar_item("directory:dir");
    assert!(pages.git_tree_command("git.sidebar.left"));
    assert!(!pages.git_sidebar_has_changes(FileMutation::Discard));

    for key in ["space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let effects = workbench.key("a", &state, 100).unwrap();
    let [Effect::Command(action)] = effects.as_slice() else {
        panic!("the directory stage binding should submit one command");
    };
    let completion = OperationCompletion::for_action(action, &workbench);
    workbench.begin_git_command(RequestId(1), action).unwrap();
    for path in ["dir/a", "dir/nested/b"] {
        assert_eq!(
            workbench.pages.pending_git_file_side(path),
            Some(DiffSide::Staged)
        );
    }
    assert!(!workbench.pages.git_path_pending("dir2/c"));
    let pages = &workbench.git.as_ref().unwrap().pages;
    assert_eq!(pages.primary_item(), Some("directory:dir"));
    assert!(!pages.git_sidebar_has_changes(FileMutation::Stage));
    let OperationCompletion::GitSidebarStage {
        subscription_id,
        next_file,
    } = completion
    else {
        panic!("the next unstaged file should be captured before staging");
    };
    workbench.finish_git_command(RequestId(1), Some(&CommandOutcome::Applied));
    workbench
        .advance_git_sidebar(subscription_id, &next_file, &state)
        .unwrap();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:dir2/c")
    );
}

#[test]
fn unstaging_a_collapsed_directory_predicts_only_staged_files_and_keeps_the_cursor_on_it() {
    use crate::client_commands::OperationCompletion;

    let (mut workbench, state) = browser();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["dir/a", "dir/nested/b", "dir/new", "dir2/c", "z"];
    let snapshot = git_worktree_snapshot(
        &state,
        &files,
        &["dir/a", "dir/nested/b", "dir2/c"],
        &["dir/new", "z"],
    );
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        snapshot,
        &[],
    );
    let mut registry = Registry::<()>::default();
    registry.buffer_command("git.sidebar.unstage", "Unstage", "git-sidebar", "unstage");
    registry.binding(
        "git-sidebar-staged",
        "normal",
        &["space", "g", "u"],
        "git.sidebar.unstage",
    );
    workbench.set_catalog(registry.binding_catalog());
    let pages = &mut workbench.git.as_mut().unwrap().pages;
    pages.select_git_sidebar_item("directory:dir");
    assert!(pages.git_tree_command("git.sidebar.left"));

    for key in ["space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let effects = workbench.key("u", &state, 100).unwrap();
    let [Effect::Command(action)] = effects.as_slice() else {
        panic!("the directory unstage binding should submit one command");
    };
    assert!(matches!(
        OperationCompletion::for_action(action, &workbench),
        OperationCompletion::PageCommand { .. }
    ));
    workbench.begin_git_command(RequestId(1), action).unwrap();
    for path in ["dir/a", "dir/nested/b"] {
        assert_eq!(
            workbench.pages.pending_git_file_side(path),
            Some(DiffSide::Unstaged)
        );
    }
    assert!(!workbench.pages.git_path_pending("dir/new"));
    assert!(!workbench.pages.git_path_pending("dir2/c"));
    workbench.finish_git_command(RequestId(1), Some(&CommandOutcome::Applied));
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("directory:dir")
    );
}

#[test]
fn staging_across_a_directory_row_stops_at_the_last_selected_file() {
    use crate::client_commands::OperationCompletion;

    let (mut workbench, state) = open_project_diff_for(&["a/x", "b/y", "b/z"]);
    register_file_commands(&mut workbench);
    for _ in 0..2 {
        command(&mut workbench, &state, "data.extend-lines");
    }
    let action = file_command(&workbench, "git.sidebar.stage");
    let completion = OperationCompletion::for_action(&action, &workbench);
    workbench.begin_git_command(RequestId(1), &action).unwrap();
    assert!(workbench.pages.git_path_pending("a/x"));
    assert!(workbench.pages.git_path_pending("b/y"));
    assert!(!workbench.pages.git_path_pending("b/z"));
    assert!(
        matches!(completion, OperationCompletion::GitSidebarStage { next_file, .. } if next_file == "file:b/z")
    );
}

#[test]
fn whole_file_staging_keeps_its_markers_until_the_inventory_catches_up() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 7, "old\n", "new\n");
    register_file_commands(&mut workbench);
    let stage_file = file_command(&workbench, "git.sidebar.stage");
    let check_staged = |workbench: &mut Workbench| {
        let frame = workbench.render(&state, 100, 18).unwrap();
        check_sidebar(&frame, "M ");
        let (_, row) = hit(&frame, "new");
        assert!(
            frame.rows[usize::from(row)]
                .spans
                .iter()
                .any(|span| span.style == "added.marker.staged")
        );
    };
    workbench
        .begin_git_command(RequestId(1), &stage_file)
        .unwrap();
    check_staged(&mut workbench);
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let position = workbench.documents.position(7, 1).unwrap();
    let error = workbench
        .native(
            "git.diff.unstage-hunk",
            Value::Null,
            &state,
            &mut Vec::new(),
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "wait for Git to finish updating this file"
    );
    assert_eq!(workbench.documents.position(7, 1).unwrap(), position);
    command(&mut workbench, &state, "git.sidebar.focus");
    assert!(
        workbench
            .begin_git_command(RequestId(2), &stage_file)
            .is_err()
    );
    assert!(
        !workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .git_sidebar_selection_has_changes(DiffSide::Staged)
    );
    let files = &["alpha.txt"];
    let earlier = git_worktree_snapshot(&state, files, &[], files);
    let staged = git_worktree_snapshot(&state, files, files, &[]);
    let receipt = CommandOutcome::GitUpdated { scan: staged.scan };
    workbench.finish_git_command(RequestId(1), Some(&receipt));
    check_staged(&mut workbench);

    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(&mut workbench, &state, read.0, generation, earlier, &[]);
    check_staged(&mut workbench);
    assert!(
        workbench
            .begin_git_command(RequestId(2), &stage_file)
            .is_err()
    );
    publish_project_sidebar(&mut workbench, &state, read.0, generation, staged, &[]);
    check_staged(&mut workbench);
    let unstage = file_command(&workbench, "git.sidebar.unstage");
    workbench.begin_git_command(RequestId(3), &unstage).unwrap();
    check_sidebar(&workbench.render(&state, 100, 18).unwrap(), " M");
    workbench.finish_git_command(RequestId(1), Some(&receipt));
    check_sidebar(&workbench.render(&state, 100, 18).unwrap(), " M");
    workbench.finish_git_command(
        RequestId(3),
        Some(&CommandOutcome::Failed {
            error: zess_error::ErrorReport::message("index changed"),
        }),
    );
    check_staged(&mut workbench);
}

#[test]
fn a_comparison_update_before_the_write_cannot_confirm_it() {
    let (mut workbench, state) = browser();
    let (subscription_id, generation) = open_git_sidebar(&mut workbench, &state);
    let files = &["alpha.txt"];
    let publish = |workbench: &mut Workbench, snapshot| {
        publish_project_sidebar(
            workbench,
            &state,
            subscription_id,
            generation,
            snapshot,
            &[],
        );
    };
    publish(
        &mut workbench,
        git_worktree_snapshot(&state, files, &[], files),
    );
    register_file_commands(&mut workbench);
    let action = file_command(&workbench, "git.sidebar.stage");
    workbench.begin_git_command(RequestId(1), &action).unwrap();

    let missing = git_worktree_snapshot(&state, files, &[], files);
    let earlier = git_worktree_snapshot(&state, files, &[], files);
    let staged = git_worktree_snapshot(&state, files, files, &[]);
    let mut delta = earlier.delta_from(&missing).unwrap();
    delta.changed_comparisons.push("alpha.txt".into());
    workbench
        .apply_resource(
            ResourceUpdate {
                subscription_id,
                generation,
                kind: ResourceUpdateKind::Page,
                document_scoped: false,
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                metadata: None,
                document: None,
                output: PluginOutput {
                    git_worktree: Some(zess_git::GitWorktreeUpdate::Delta(delta)),
                    ..Default::default()
                },
            },
            &state,
        )
        .unwrap();
    workbench.finish_git_command(
        RequestId(1),
        Some(&CommandOutcome::GitUpdated { scan: staged.scan }),
    );
    publish(&mut workbench, earlier);
    check_sidebar(&workbench.render(&state, 100, 18).unwrap(), "M ");
    assert!(workbench.begin_git_command(RequestId(2), &action).is_err());
    publish(&mut workbench, staged);
    assert!(
        workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .git_sidebar_selection_has_changes(DiffSide::Staged)
    );
}

#[test]
fn whole_file_writes_keep_both_markers_when_the_worktree_may_match_head() {
    let files = &["alpha.txt"];
    for name in ["git.sidebar.stage", "git.sidebar.unstage"] {
        let (mut workbench, state) = browser();
        let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
        let mixed = git_worktree_snapshot(&state, files, files, files);
        publish_project_sidebar(&mut workbench, &state, subscription, generation, mixed, &[]);
        register_file_commands(&mut workbench);
        let action = file_command(&workbench, name);
        workbench.begin_git_command(RequestId(1), &action).unwrap();
        check_sidebar(&workbench.render(&state, 100, 18).unwrap(), "MM");
        assert!(workbench.begin_git_command(RequestId(2), &action).is_err());

        let clean = git_worktree_snapshot(&state, &[], &[], &[]);
        let receipt = CommandOutcome::GitUpdated { scan: clean.scan };
        publish_project_sidebar(&mut workbench, &state, subscription, generation, clean, &[]);
        workbench.finish_git_command(RequestId(1), Some(&receipt));
        assert!(!workbench.pages.git_path_pending("alpha.txt"));
    }
}

#[test]
fn unstaging_a_rename_or_copy_keeps_the_original_status_until_git_resolves_the_paths() {
    use zess_git::{TrackedChange, WorktreeEntryStatus};

    let files = &["alpha.txt"];
    for index in [TrackedChange::Renamed, TrackedChange::Copied] {
        let (mut workbench, state) = browser();
        let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
        let mut staged = git_worktree_snapshot(&state, files, files, &[]);
        staged.entries[0].original_path = Some("old".into());
        staged.entries[0].status = WorktreeEntryStatus::Tracked {
            index,
            worktree: TrackedChange::Unmodified,
        };
        publish_project_sidebar(
            &mut workbench,
            &state,
            subscription,
            generation,
            staged,
            &[],
        );
        register_file_commands(&mut workbench);
        let action = file_command(&workbench, "git.sidebar.unstage");
        let before = sidebar_row(&workbench.render(&state, 140, 18).unwrap());
        workbench.begin_git_command(RequestId(1), &action).unwrap();
        assert_eq!(
            sidebar_row(&workbench.render(&state, 140, 18).unwrap()),
            before
        );
        assert!(workbench.pages.pending_git_file_side("alpha.txt").is_none());
        assert!(workbench.begin_git_command(RequestId(2), &action).is_err());
    }
}

#[test]
fn staging_a_recreated_path_keeps_its_deletion_and_untracked_status() {
    use zess_git::{TrackedChange, WorktreeEntryStatus};

    let (mut workbench, state) = browser();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let mut snapshot = git_worktree_snapshot(&state, &["alpha.txt", "alpha.txt"], &[], &[]);
    snapshot.entries[0].status = WorktreeEntryStatus::Tracked {
        index: TrackedChange::Deleted,
        worktree: TrackedChange::Unmodified,
    };
    snapshot.entries[1].status = WorktreeEntryStatus::Untracked;
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        snapshot,
        &[],
    );
    register_file_commands(&mut workbench);
    let action = file_command(&workbench, "git.sidebar.stage");
    let before = workbench.render(&state, 100, 18).unwrap();
    let rows = before.rows.iter().map(|row| {
        row.spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>()
    });
    assert_eq!(rows.filter(|row| row.contains("D? alpha.txt")).count(), 1);
    workbench.begin_git_command(RequestId(1), &action).unwrap();
    check_sidebar(&workbench.render(&state, 100, 18).unwrap(), "D?");
    assert!(workbench.pages.pending_git_file_side("alpha.txt").is_none());
    assert!(workbench.begin_git_command(RequestId(2), &action).is_err());
}

#[test]
fn cancelling_a_queued_commit_allows_document_staging_again() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 7, "old\n", "new\n");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let mut effects = Vec::new();
    workbench
        .native(
            "git",
            serde_json::json!({"argument": "commit"}),
            &state,
            &mut effects,
        )
        .unwrap();
    let Some(Effect::Command(action)) = effects.pop() else {
        panic!("git commit should submit a command");
    };
    let mut commands = crate::client_commands::ClientCommands::new();
    let completion = crate::client_commands::OperationCompletion::for_action(&action, &workbench);
    commands.enqueue(action, completion, &workbench);
    let rejected = workbench
        .native("diff.apply-selection", Value::Null, &state, &mut Vec::new())
        .unwrap_err();
    assert!(rejected.to_string().contains("pending commit"));
    assert!(!workbench.documents.is_staging(7));
    assert!(commands.cancel_queued_commits());
    command(&mut workbench, &state, "diff.apply-selection");
    assert!(workbench.documents.is_staging(7));
}

#[test]
fn staging_one_of_two_hunks_shows_both_sides_until_rejected() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "first\ncontext\nsecond\n",
        "new first\ncontext\nnew second\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "first");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, "git.diff.stage-hunk");
    let [
        DocumentRequest::Stage {
            buffer_id,
            sequence,
            ..
        },
    ] = workbench.documents.requests()[..]
    else {
        panic!("the active hunk should queue one document stage");
    };
    wait_for_prediction(&mut workbench, buffer_id);
    check_sidebar(&workbench.render(&state, 100, 18).unwrap(), "MM");
    workbench
        .apply_document(
            DocumentEvent::Failed {
                buffer_id,
                sequence,
                error: zess_error::ErrorReport::message("index changed"),
            },
            &state,
        )
        .unwrap();
    check_sidebar(&workbench.render(&state, 100, 18).unwrap(), " M");
    assert!(
        workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .git_sidebar_selection_has_changes(DiffSide::Unstaged)
    );
}

#[test]
fn project_diff_keeps_the_predicted_hunk_until_git_confirms_or_rejects_it() {
    for succeeds in [false, true] {
        let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(
            &mut workbench,
            &state,
            &read,
            7,
            "first\ncontext\nsecond\n",
            "new first\ncontext\nnew second\n",
        );
        let frame = project_frame_with_deletion(&mut workbench, &state, "first");
        let positions =
            |frame: &Frame| ["new first", "context", "new second"].map(|line| hit(frame, line));
        let original = positions(&frame);
        let has_marker = |frame: &Frame, line: &str, style: &str| {
            let row = hit(frame, line).1;
            frame.rows[usize::from(row)]
                .spans
                .iter()
                .any(|span| span.style == style)
        };
        assert!(has_marker(&frame, "new first", "added.marker"));
        assert!(has_marker(&frame, "new second", "added.marker"));
        command(&mut workbench, &state, "git.sidebar.focus-editor");
        command(&mut workbench, &state, "git.diff.stage-hunk");
        let [
            DocumentRequest::Stage {
                buffer_id,
                sequence,
                version,
                ..
            },
        ] = workbench.documents.requests()[..]
        else {
            panic!("the selected hunk should produce one stage request");
        };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            workbench.poll_syntax();
            let frame = workbench.render(&state, 100, 12).unwrap();
            assert_eq!(positions(&frame), original);
            assert!(has_marker(&frame, "new second", "added.marker"));
            if has_marker(&frame, "new first", "added.marker.staged") {
                let (x, y) = hit(&frame, "new first");
                assert_eq!(span_at(&frame, x + 1, y).style, "diff.added.word.staged");
                assert_eq!(span_at(&frame, x + 5, y).style, "diff.added.staged.shared");
                break;
            }
            assert!(has_marker(&frame, "new first", "added.marker"));
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let mut effects = Vec::new();
        assert!(
            workbench
                .native("git.diff.unstage-hunk", Value::Null, &state, &mut effects)
                .is_err()
        );
        assert!(effects.is_empty());

        let receipt = if succeeds {
            let written = index_snapshot("alpha.txt", "written", "new first\ncontext\nsecond\n");
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                snapshot: written,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &["alpha.txt"], &["alpha.txt"], &["alpha.txt"]),
                    None,
                )),
            }
        } else {
            DocumentEvent::Failed {
                buffer_id,
                sequence,
                error: zess_error::ErrorReport::message("index changed"),
            }
        };
        workbench.apply_document(receipt, &state).unwrap();
        workbench.poll_syntax();
        assert_eq!(workbench.documents.position(7, 1).unwrap().0, 0);
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(positions(&frame), original);
        let marker = if succeeds {
            "added.marker.staged"
        } else {
            "added.marker"
        };
        assert!(has_marker(&frame, "new first", marker));
        assert!(has_marker(&frame, "new second", "added.marker"));
    }
}

fn stage_single_line_hunk(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    buffer: u64,
    index: &IndexSnapshot,
    original: std::ops::Range<usize>,
    modified: std::ops::Range<usize>,
) -> u64 {
    for key in ["space", "g", "a"] {
        workbench.key(key, state, 100).unwrap();
    }
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id,
            sequence,
            version,
            request,
        },
    ] = requests.as_slice()
    else {
        panic!("the focused change should produce one stage request")
    };
    assert_eq!((*buffer_id, *version), (buffer, 1));
    assert_eq!(request.index, index.index);
    assert_eq!(
        request.changes,
        [zess_git::LineChange { original, modified }]
    );
    *sequence
}

#[test]
fn only_a_successful_stage_at_an_unchanged_cursor_advances_to_the_next_hunk() {
    for (succeeds, motion, selected, expected_row) in [
        (false, None, false, 0),
        (true, None, false, 9),
        (true, Some("mouse"), false, 0),
        (true, Some("jk"), false, 0),
        (true, None, true, 9),
    ] {
        let files = ["alpha.txt"];
        let (mut workbench, state, before) = open_unstaged_project(&files);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let context = numbered_lines("context", 1..=8);
        let head = format!("first\n{context}second\n");
        let current = format!("new first\n{context}new second\n");
        let original = index_snapshot("alpha.txt", &"a".repeat(40), &head);
        publish_project_file(&mut workbench, &state, &read, 7, &head, &current);
        let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "first", 7);
        assert!(
            !frame
                .rows
                .iter()
                .any(|row| fixtures::row_text(row).contains("new second"))
        );
        command(&mut workbench, &state, "git.sidebar.focus-editor");
        if selected {
            workbench.key("v", &state, 100).unwrap();
        }
        let sequence = stage_single_line_hunk(&mut workbench, &state, 7, &original, 0..1, 0..1);
        assert_eq!(workbench.documents.position(7, 1).unwrap().0, 0);

        assert!(command(&mut workbench, &state, "git.diff.stage-hunk").is_empty());
        assert!(workbench.documents.requests().is_empty());

        if motion == Some("mouse") {
            mouse(&mut workbench, &state, &frame, MouseKind::Press, "first");
            assert!(workbench.active_git_baseline().is_some());
        } else if motion == Some("jk") {
            for key in ["j", "k"] {
                workbench.key(key, &state, 100).unwrap();
            }
        }

        let written = index_snapshot(
            "alpha.txt",
            "written",
            &format!("new first\n{context}second\n"),
        );
        let receipt = if succeeds {
            DocumentEvent::Staged {
                buffer_id: 7,
                sequence,
                version: 1,
                snapshot: written.clone(),
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &files, &files, &files),
                    Some(&before),
                )),
            }
        } else {
            DocumentEvent::Failed {
                buffer_id: 7,
                sequence,
                error: zess_error::ErrorReport::message("index changed"),
            }
        };
        workbench.apply_document(receipt, &state).unwrap();
        workbench.poll_git_comparison();
        assert_eq!(workbench.documents.position(7, 1).unwrap().0, 0);
        if !succeeds {
            continue;
        }
        let [staged] = comparison_reads(&workbench).try_into().unwrap();
        assert_eq!(staged.2, DiffSide::Staged);
        publish_index_blob(&mut workbench, &state, &staged, 9, &head, &written);
        let deadline = Instant::now() + Duration::from_secs(2);
        while workbench.git_selection_side(&state).is_none() {
            workbench.poll_git_comparison();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(workbench.documents.position(7, 1).unwrap().0, expected_row);
        if expected_row == 9 {
            let advanced = workbench.render(&state, 100, 7).unwrap();
            assert_eq!(advanced.cursor.unwrap().1, hit(&advanced, "new second").1);
            let next = stage_single_line_hunk(&mut workbench, &state, 7, &written, 9..10, 9..10);
            assert_ne!(next, sequence);
        }
    }
}

#[test]
fn staging_the_right_side_of_a_shorter_replacement_advances_to_the_next_deleted_row() {
    let files = ["note.txt"];
    let (mut workbench, state, before) = open_unstaged_project(&files);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let index = "H1\nH2\nOLD_A\nOLD_B\nOLD_C\nT1\nT2\nOLD_Z\n";
    let current = "H1\nH2\nADD_ONE\nT1\nT2\nnew-last\n";
    publish_project_file(&mut workbench, &state, &read, 7, index, current);
    command(&mut workbench, &state, "git.diff.layout.split");
    let frame = project_frame_with_deletion(&mut workbench, &state, "OLD_B");
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "ADD_ONE");
    }
    workbench.key("v", &state, 100).unwrap();
    let original = index_snapshot("note.txt", &"a".repeat(40), index);
    let sequence = stage_single_line_hunk(&mut workbench, &state, 7, &original, 5..5, 2..3);
    let written = index_snapshot("note.txt", "written", &index.replace("T1", "ADD_ONE\nT1"));
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id: 7,
                sequence,
                version: 1,
                snapshot: written.clone(),
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &files, &files, &files),
                    Some(&before),
                )),
            },
            &state,
        )
        .unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_index_blob(&mut workbench, &state, &staged, 9, index, &written);
    let deadline = Instant::now() + Duration::from_secs(2);
    while workbench.git_selection_side(&state).is_none() {
        workbench.poll_git_comparison();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(frame.cursor.unwrap().1, hit(&frame, "OLD_B").1);
    let (baseline, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(baseline.view(BASELINE_VIEW).cursor().0, 3);
}

#[test]
fn staging_an_insertion_in_the_unstaged_view_advances_to_the_shifted_deletion() {
    let files = ["note.txt"];
    let state = SessionSnapshot {
        workspace_root: "/repo".into(),
        buffers: vec![zess_protocol::BufferSummary {
            id: 7,
            kind: BufferKind::Text {
                path: Some("/repo/note.txt".into()),
            },
            modified: false,
            deleted: false,
            language: zess_protocol::LanguageCapabilities::default(),
            diagnostics: None,
        }],
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let before = git_worktree_snapshot(&state, &files, &files, &files);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        before.clone(),
        &[],
    );
    let context = numbered_lines("context", 1..=8);
    let tail = numbered_lines("tail", 1..=4);
    let head = format!("{context}removed\n{tail}old ending\n");
    let index = head.replace("old ending", "staged ending");
    let current = format!("inserted\n{context}{tail}staged ending\n");
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &unstaged, 7, &index, &current);
    workbench.render(&state, 100, 24).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &staged, 9, &head, &index);
    command(&mut workbench, &state, "git.diff.layout.split");
    project_frame_with_deletion_at_height(&mut workbench, &state, "old ending", 24);
    command(&mut workbench, &state, "git.diff.show-unstaged");
    command(&mut workbench, &state, HunkMotion::First.id());
    let original = index_snapshot("note.txt", &"a".repeat(40), &index);
    let sequence = stage_single_line_hunk(&mut workbench, &state, 7, &original, 0..0, 0..1);
    let written = index_snapshot("note.txt", "written", &format!("inserted\n{index}"));
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id: 7,
                sequence,
                version: 1,
                snapshot: written.clone(),
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &files, &files, &files),
                    Some(&before),
                )),
            },
            &state,
        )
        .unwrap();
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(refresh.2, DiffSide::Unstaged);
    publish_comparison(
        &mut workbench,
        &state,
        &refresh,
        7,
        GitComparison::Unstaged {
            target: refresh.3.clone(),
            baseline: written.clone(),
        },
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while workbench.active_git_baseline().is_none() {
        workbench.poll_git_comparison();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let (baseline, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(baseline.view(BASELINE_VIEW).cursor().0, 9);
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(frame.cursor.unwrap().1, hit(&frame, "removed").1);
    let next = stage_single_line_hunk(&mut workbench, &state, 7, &written, 9..10, 9..9);
    assert_ne!(next, sequence);
}

#[test]
fn staging_can_continue_in_the_next_file_while_the_previous_file_refreshes() {
    let files = ["a.txt", "b.txt"];
    let (mut workbench, state, before) = open_unstaged_project(&files);
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    let original = index_snapshot("a.txt", &"a".repeat(40), "old a\n");
    show_project_file(&mut workbench, &state, &first, 7, &original.text, "new a\n");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let sequence = stage_single_line_hunk(&mut workbench, &state, 7, &original, 0..1, 0..1);
    let written = index_snapshot("a.txt", "written", "new a\n");
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id: 7,
                sequence,
                version: 1,
                snapshot: written,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &files, &["a.txt"], &["b.txt"]),
                    Some(&before),
                )),
            },
            &state,
        )
        .unwrap();
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    let reads = comparison_reads(&workbench);
    let next = reads.iter().find(|read| read.3.path == "b.txt").unwrap();
    assert_eq!(next.2, DiffSide::Unstaged);
    let index = index_snapshot("b.txt", &"a".repeat(40), "heading\nold b\n");
    publish_project_file(
        &mut workbench,
        &state,
        next,
        8,
        &index.text,
        "heading\nnew b\n",
    );
    let moved = project_frame_with_deletion(&mut workbench, &state, "old b");
    assert_eq!(moved.cursor.unwrap().1, hit(&moved, "new b").1);
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    stage_single_line_hunk(&mut workbench, &state, 8, &index, 1..2, 1..2);
}
