use super::*;

#[test]
fn directory_page_requests_reveal_the_existing_git_sidebar_and_project_diff() {
    let mut terminal = fixtures::Terminal::document("note");
    let mut commands = crate::client_commands::ClientCommands::new();
    let mut ui = crate::ClientUiState {
        notice: None,
        session_errors_dismissed: false,
        dirty: false,
    };
    let workbench = &mut terminal.workbench;
    let state = &mut terminal.state;
    let document = workbench.active_pane().unwrap();

    for id in [1, 2] {
        state.client_actions.push(zess_protocol::ClientAction {
            id,
            kind: zess_protocol::ClientActionKind::OpenDirectoryPage {
                page: zess_plugin::DirectoryPage::Git,
            },
        });
        assert!(commands.queue_workspace_action(state, workbench, &mut ui));
        assert!(workbench.git_sidebar_focused());
        assert!(workbench.git_sidebar_pane(workbench.active_pane().unwrap().view_id));
        assert!(matches!(
            workbench.pane_surface(document.view_id),
            PaneSurface::ProjectDiff
        ));
        assert_eq!(workbench.pane_rectangles(140, 20).len(), 2);
        workbench.focus_pane(document.view_id);
    }
}

#[test]
fn a_pending_comparison_survives_closing_the_diff_that_requested_it() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    command(&mut workbench, &state, "git.sidebar.open");
    let original = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "vsplit");
    let copy = workbench.active_pane().unwrap();
    workbench.render(&state, 140, 14).unwrap();
    workbench.focus_pane(original.view_id);
    command(&mut workbench, &state, "quit");
    workbench.focus_pane(copy.view_id);
    assert!(comparison_reads(&workbench).is_empty());

    show_project_file(&mut workbench, &state, &read, 8, "old", "live");
    assert_eq!(
        workbench.active_document(&state),
        Some(DocumentPane {
            buffer_id: 8,
            ..copy
        })
    );
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn restoring_a_project_preserves_the_visible_file_in_each_diff() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let original = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "vsplit");
    let copy = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "git.sidebar.focus");
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git.sidebar.open");
    assert_eq!(workbench.active_pane().unwrap().view_id, original.view_id);

    let mut restored = restore_project(&workbench, &mut state, &["alpha.txt", "beta.txt"]);
    let [beta, alpha] = comparison_reads(&restored).try_into().unwrap();
    assert_eq!((&*beta.3.path, &*alpha.3.path), ("beta.txt", "alpha.txt"));
    publish_project_file(&mut restored, &state, &beta, 8, "base", "beta");
    publish_project_file(&mut restored, &state, &alpha, 7, "old", "alpha");
    restored.render(&state, 160, 16).unwrap();
    assert_eq!(restored.active_document(&state).unwrap().buffer_id, 8);
    restored.focus_pane(copy.view_id);
    assert_eq!(restored.active_document(&state).unwrap().buffer_id, 7);
}

#[test]
fn restoring_a_project_keeps_the_chosen_layout_when_the_active_file_is_gone() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git.diff.layout.unified");

    let mut restored = restore_project(&workbench, &mut state, &["beta.txt"]);
    let [beta] = comparison_reads(&restored).try_into().unwrap();
    publish_project_file(&mut restored, &state, &beta, 8, "beta base", "beta live");
    let frame = project_frame_with_deletion(&mut restored, &state, "beta base");
    assert!(hit(&frame, "beta base").1 < hit(&frame, "beta live").1);
}

#[test]
fn a_diff_keeps_its_unsaved_worktree_while_waiting_for_the_first_snapshot() {
    let (mut workbench, mut state) = open_project_diff_for(&["beta.txt"]);
    state.buffers.push(zess_protocol::BufferSummary {
        id: 8,
        kind: BufferKind::Text { path: None },
        modified: true,
        deleted: false,
        language: zess_protocol::LanguageCapabilities::default(),
        diagnostics: None,
    });
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        8,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot(&read.3.path, &"a".repeat(40), "base\n"),
        },
    );
    assert!(workbench.stack_documents().contains(&8));
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    assert!(
        workbench
            .native("write-quit", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    assert!(workbench.active_git_project());
}

fn open_combined_project_diff() -> (Workbench, SessionSnapshot, u64) {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    let (workbench, subscription, _) = open_combined_note(&state);
    (workbench, state, subscription)
}

fn open_combined_note(state: &SessionSnapshot) -> (Workbench, u64, zess_git::GitWorktreeSnapshot) {
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, state);
    let files = ["note.txt"];
    let before = git_worktree_snapshot(state, &files, &files, &files);
    publish_project_sidebar(
        &mut workbench,
        state,
        subscription,
        generation,
        before.clone(),
        &[],
    );
    (workbench, subscription, before)
}

fn publish_staged_first_line(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    staged: &ComparisonRead,
    head: &str,
    index: &str,
) {
    publish_comparison(
        workbench,
        state,
        staged,
        9,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: staged.3.clone(),
            baseline: head.into(),
            patch_revision: Some(7),
            hunks: vec![StagedHunk {
                change: zess_git::LineChange {
                    original: 0..1,
                    modified: 0..1,
                },
                rows: PatchRow(3)..=PatchRow(4),
            }],
        },
    );
    workbench.documents.requests();
    publish_project_snapshot(workbench, state, 9, DiffSide::Staged, index);
}

fn assert_first_hunk_unstaged(
    effects: &[Effect],
    subscription: u64,
    target: &zess_git::DiffTarget,
) {
    let [
        Effect::Command(CommandAction::ApplyPagePatch {
            subscription_id,
            request,
        }),
    ] = effects
    else {
        panic!("expected one staged patch to be reversed");
    };
    assert_eq!(*subscription_id, subscription);
    assert_eq!(&request.target, target);
    assert_eq!(request.side, DiffSide::Staged);
    assert_eq!(request.revision, 7);
    assert_eq!(request.rows, [PatchRow(3)..=PatchRow(4)]);
}

fn open_staged_note() -> (Workbench, SessionSnapshot, ComparisonRead) {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Staged,
        &["note.txt"],
    );
    command(&mut workbench, &state, "git.sidebar.open");
    let [live] = comparison_reads(&workbench).try_into().unwrap();
    (workbench, state, live)
}

fn publish_filtered_worktree(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    live: &ComparisonRead,
    head: &str,
    current: &str,
) -> ComparisonRead {
    let mut baseline = index_snapshot(&live.3.path, &"a".repeat(40), current);
    let mut changes = zess_git::StagedLines::compare(head, current);
    changes.filtered_head = Some(Box::new(zess_git::FilteredHead {
        oid: "head".into(),
        text: head.into(),
    }));
    baseline.staged = Some(changes);
    publish_comparison(
        workbench,
        state,
        live,
        7,
        GitComparison::Unstaged {
            target: live.3.clone(),
            baseline,
        },
    );
    workbench.documents.requests();
    publish_project_snapshot(workbench, state, 7, DiffSide::Unstaged, current);
    let [staged] = comparison_reads(workbench).try_into().unwrap();
    staged
}

#[test]
fn opening_a_fully_staged_file_finds_the_first_hunk_in_the_editable_worktree() {
    let (mut workbench, state, live) = open_staged_note();
    let current = "header\r\nindexed\r\n";
    let staged = publish_filtered_worktree(
        &mut workbench,
        &state,
        &live,
        "header\r\noriginal\r\n",
        current,
    );
    publish_project_file(
        &mut workbench,
        &state,
        &staged,
        9,
        "header\noriginal\n",
        "header\nindexed\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "original");
    assert_eq!(frame.cursor, Some(hit(&frame, "indexed")));
    assert_eq!(workbench.documents.position(7, 1), Some((1, 0)));
    command(&mut workbench, &state, "insert");
    workbench.paste("live ", &state).unwrap();
    assert_eq!(
        workbench.documents.text(7).unwrap().text(),
        "header\r\nlive indexed\r\n"
    );
    assert_eq!(
        workbench.documents.text(9).unwrap().text(),
        "header\nindexed\n"
    );
    assert!(workbench.documents.text(9).unwrap().readonly());
}

#[test]
fn a_filter_that_reorders_lines_keeps_unstage_in_the_raw_index_comparison() {
    let (mut workbench, state, live) = open_staged_note();
    let staged = publish_filtered_worktree(
        &mut workbench,
        &state,
        &live,
        "last\ncontext\nfirst\n",
        "edited last\ncontext\nedited first\n",
    );
    publish_staged_first_line(
        &mut workbench,
        &state,
        &staged,
        "first\ncontext\nlast\n",
        "edited first\ncontext\nedited last\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "last");
    assert!(workbench.git_cursor_hunk(&state).is_none());
    let mut effects = Vec::new();
    assert!(
        workbench
            .native("git.diff.unstage-hunk", Value::Null, &state, &mut effects)
            .is_err()
    );
    assert!(effects.is_empty());
    command(&mut workbench, &state, "git.diff.show-staged");
    project_frame_with_deletion(&mut workbench, &state, "first");
    let effects = command(&mut workbench, &state, "git.diff.unstage-hunk");
    assert_first_hunk_unstaged(&effects, staged.0, &staged.3);
}

#[test]
fn a_binary_head_reports_the_comparison_error_and_allows_the_worktree_view() {
    let (mut workbench, state, live) = open_staged_note();
    let staged = publish_staged_worktree(&mut workbench, &state, &live, 7, "plain text\n");
    publish_comparison_outcome(
        &mut workbench,
        &state,
        &staged,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    hit(&workbench.render(&state, 100, 12).unwrap(), "Binary file");
    command(&mut workbench, &state, "git.diff.show-unstaged");
    hit(&workbench.render(&state, 100, 12).unwrap(), "plain text");
}

#[test]
fn unstaging_the_last_staged_change_keeps_the_cursor_in_the_worktree() {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["note.txt"];
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Staged,
        &files,
    );
    let [live] = comparison_reads(&workbench).try_into().unwrap();
    let head = "original\ncontext\n";
    let index = "new text\ncontext\n";
    let staged = publish_staged_worktree(&mut workbench, &state, &live, 7, index);
    publish_staged_first_line(&mut workbench, &state, &staged, head, index);
    let frame = project_frame_with_deletion(&mut workbench, &state, "original");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "text");
    assert_eq!(workbench.documents.position(7, 1), Some((0, 4)));
    let effects = command(&mut workbench, &state, "git.diff.unstage-hunk");
    let [Effect::Command(action)] = effects.as_slice() else {
        panic!("the staged hunk should produce a patch")
    };
    let id = zess_protocol::RequestId(11);
    workbench.begin_git_command(id, action).unwrap();
    let after = git_worktree_snapshot(&state, &files, &[], &files);
    workbench.finish_git_command(
        id,
        Some(&zess_protocol::CommandOutcome::GitUpdated { scan: after.scan }),
    );
    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        after,
        &files,
    );
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(unstaged.2, DiffSide::Unstaged);
    publish_project_file(&mut workbench, &state, &unstaged, 7, head, index);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while project_pane(&workbench).buffer_id != 7 {
        workbench.poll_git_comparison();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let refreshed = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(refreshed.cursor, Some(hit(&frame, "text")));
    assert_eq!(workbench.documents.position(7, 1), Some((0, 4)));
}

fn open_explicit_staged_comparison(remaining: bool) -> (Workbench, SessionSnapshot, u64) {
    let (mut workbench, state, subscription) = open_combined_project_diff();
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    let head = if remaining {
        "old a\ncontext\nold b\nold second\nend\n"
    } else {
        "new a\ncontext\nold b\nold second\nend\n"
    };
    let index = "new a\ncontext\nnew long b\nnew second\nend\n";
    let live = "new a\ncontext\nnew long b\nnew second\nworking\n";
    publish_project_file(&mut workbench, &state, &unstaged, 7, index, live);
    workbench.render(&state, 100, 20).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    let mut hunks = Vec::new();
    if remaining {
        hunks.push(StagedHunk {
            change: zess_git::LineChange {
                original: 0..1,
                modified: 0..1,
            },
            rows: PatchRow(3)..=PatchRow(4),
        });
    }
    hunks.push(StagedHunk {
        change: zess_git::LineChange {
            original: 2..4,
            modified: 2..4,
        },
        rows: PatchRow(6)..=PatchRow(9),
    });
    publish_comparison(
        &mut workbench,
        &state,
        &staged,
        9,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: staged.3.clone(),
            baseline: head.into(),
            patch_revision: Some(7),
            hunks,
        },
    );
    publish_project_snapshot(&mut workbench, &state, 9, DiffSide::Staged, index);
    project_frame_with_deletion(&mut workbench, &state, "old second");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, "git.diff.show-staged");
    project_frame_with_deletion(&mut workbench, &state, "old second");
    assert_eq!(workbench.documents.position(7, 1), Some((0, 0)));
    (workbench, state, subscription)
}

#[test]
fn review_quotes_use_head_and_index_in_the_explicit_staged_comparison() {
    use zess_plugin::review::{IndexRepresentation, ReviewQuote, ReviewSource};
    let (mut workbench, state, _) = open_explicit_staged_comparison(true);
    let frame = workbench.render(&state, 100, 20).unwrap();
    for (marker, source, code) in [
        (
            "old second",
            ReviewSource::Head {
                path: "note.txt".into(),
            },
            "old second\n",
        ),
        (
            "new second",
            ReviewSource::Index {
                path: "note.txt".into(),
                representation: IndexRepresentation::Blob,
            },
            "new second\n",
        ),
    ] {
        for kind in [MouseKind::Press, MouseKind::Release] {
            mouse(&mut workbench, &state, &frame, kind, marker);
        }
        assert_eq!(
            workbench.selected_lines(&state).unwrap(),
            ReviewQuote {
                source,
                start_line: 4,
                end_line: 4,
                code: code.into()
            }
        );
    }
}

#[test]
fn review_quotes_in_a_combined_comparison_skip_the_intermediate_index() {
    use zess_plugin::review::{ReviewQuote, ReviewSource};
    let (mut workbench, state, _) = open_combined_project_diff();
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &unstaged, 7, "index\n", "live\n");
    workbench.render(&state, 100, 20).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_staged_first_line(&mut workbench, &state, &staged, "original\n", "index\n");
    let frame = project_frame_with_deletion(&mut workbench, &state, "original");
    for (marker, source, code) in [
        (
            "original",
            ReviewSource::Head {
                path: "note.txt".into(),
            },
            "original\n",
        ),
        (
            "live",
            ReviewSource::Document {
                path: "note.txt".into(),
            },
            "live\n",
        ),
    ] {
        for kind in [MouseKind::Press, MouseKind::Release] {
            mouse(&mut workbench, &state, &frame, kind, marker);
        }
        assert_eq!(
            workbench.selected_lines(&state).unwrap(),
            ReviewQuote {
                source,
                start_line: 1,
                end_line: 1,
                code: code.into()
            }
        );
    }
}

#[test]
fn unstaging_from_the_explicit_staged_comparison_keeps_the_visible_selections() {
    let cursors = [1, 3].map(|row| zess_text::Cursor {
        row,
        anchor_row: row,
        column: 3,
        anchor_column: 1,
    });
    for remaining in [true, false] {
        let (mut workbench, state, subscription) = open_explicit_staged_comparison(remaining);
        workbench
            .documents
            .text_mut(9)
            .unwrap()
            .set_selections(1, &cursors, 1);
        let effects = command(&mut workbench, &state, "git.diff.unstage-hunk");
        let [Effect::Command(action @ CommandAction::ApplyPagePatch { request, .. })] =
            effects.as_slice()
        else {
            panic!("the second hunk should produce one patch")
        };
        assert_eq!(request.rows, [PatchRow(6)..=PatchRow(9)]);
        let id = zess_protocol::RequestId(11);
        workbench.begin_git_command(id, action).unwrap();
        let files = ["note.txt"];
        let staged = if remaining { &files[..] } else { &[] };
        let after = git_worktree_snapshot(&state, &files, staged, &files);
        workbench.finish_git_command(
            id,
            Some(&zess_protocol::CommandOutcome::GitUpdated { scan: after.scan }),
        );
        let generation = sidebar_generation(&workbench);
        publish_project_sidebar(
            &mut workbench,
            &state,
            subscription,
            generation,
            after,
            &files,
        );
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        let index = "new a\ncontext\nold b\nold second\nend\n";
        let buffer = if remaining {
            assert_eq!(read.2, DiffSide::Staged);
            publish_project_file(
                &mut workbench,
                &state,
                &read,
                10,
                "old a\ncontext\nold b\nold second\nend\n",
                index,
            );
            10
        } else {
            assert_eq!(read.2, DiffSide::Unstaged);
            publish_comparison(
                &mut workbench,
                &state,
                &read,
                7,
                GitComparison::Unstaged {
                    target: read.3.clone(),
                    baseline: index_snapshot("note.txt", "updated", index),
                },
            );
            7
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while project_pane(&workbench).buffer_id != buffer
            || workbench.active_document(&state).is_none()
        {
            workbench.poll_git_comparison();
            workbench.render(&state, 100, 12).unwrap();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let text = workbench.documents.text(buffer).unwrap();
        assert_eq!(text.selections(1), cursors);
        assert_eq!(text.view(1).selection().primary_index(), 1);
    }
}

#[test]
fn an_exact_index_to_live_change_skips_unstage_and_stages_the_live_text() {
    let (mut workbench, state, _) = open_combined_project_diff();
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    let head = "original\ncontext\nlast\n";
    let index = "indexed\ncontext\nlast\n";
    let live = "working\ncontext\nchanged\n";
    publish_project_file(&mut workbench, &state, &unstaged, 7, index, live);
    workbench.render(&state, 100, 12).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_staged_first_line(&mut workbench, &state, &staged, head, index);
    let frame = project_frame_with_deletion(&mut workbench, &state, "original");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "working");
    assert!(command(&mut workbench, &state, "git.diff.unstage-hunk").is_empty());
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(workbench.documents.position(7, 1), Some((0, 0)));

    command(&mut workbench, &state, "git.diff.stage-hunk");
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id: 7,
            request,
            ..
        },
    ] = requests.as_slice()
    else {
        panic!("the cursor hunk should produce a single stage request");
    };
    assert_eq!(
        zess_git::stage_changes(index, live, &request.changes).unwrap(),
        "working\ncontext\nlast\n"
    );
}

#[test]
fn staging_a_backward_range_centers_the_next_line_inside_a_tall_hunk() {
    let (mut workbench, state, _) = open_combined_project_diff();
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    let head = "old\ntail\n";
    let index = format!("{}tail\n", numbered_lines("added", 1..=16));
    let current = format!("{}tail\n", numbered_lines("added", 1..=48));
    publish_project_file(&mut workbench, &state, &unstaged, 7, &index, &current);
    workbench.render(&state, 100, 24).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &staged, 9, head, &index);
    let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "old", 24);
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "added 16");
    }
    for key in ["v", "k", "space", "g", "a"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(workbench.documents.requests().is_empty());
    let frame = workbench.render(&state, 100, 11).unwrap();
    let row = frame.cursor.unwrap().1;
    assert_eq!(row, hit(&frame, "added 17").1);
    assert!(row.abs_diff(4) <= 1, "cursor on screen row {row}");
}

#[test]
fn staging_selected_additions_advances_within_the_same_combined_and_unstaged_hunk() {
    let state = SessionSnapshot {
        workspace_root: "/repo".into(),
        editor_options: zess_plugin::EditorOptions {
            mouse: true,
            ..Default::default()
        },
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
    let (mut workbench, _, before) = open_combined_note(&state);
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    let head = "old\ncontext\n";
    let index = "indexed\ncontext\n";
    let live = "indexed\n\npending\ncontext\n";
    publish_project_file(&mut workbench, &state, &unstaged, 7, index, live);
    workbench.render(&state, 100, 12).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_staged_first_line(&mut workbench, &state, &staged, head, index);
    let frame = project_frame_with_deletion(&mut workbench, &state, "old");
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "indexed");
    }
    workbench.key("v", &state, 100).unwrap();
    command(&mut workbench, &state, "select-lines");
    assert!(command(&mut workbench, &state, "git.diff.stage-hunk").is_empty());
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(workbench.documents.position(7, 1), Some((1, 0)));
    assert!(!workbench.git_has_selection(&state));

    command(&mut workbench, &state, "git.diff.show-unstaged");
    for key in ["v", "space", "g", "a"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            request,
            sequence,
            version,
            ..
        },
    ] = requests.as_slice()
    else {
        panic!("the blank addition should produce one stage request");
    };
    let written = zess_git::stage_changes(index, live, &request.changes).unwrap();
    assert_eq!(written, "indexed\n\ncontext\n");
    let files = ["note.txt"];
    let snapshot = index_snapshot("note.txt", "written", &written);
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id: 7,
                sequence: *sequence,
                version: *version,
                snapshot: snapshot.clone(),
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
            baseline: snapshot,
        },
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while workbench.documents.position(7, 1) != Some((2, 0)) {
        workbench.poll_git_comparison();
        assert!(
            std::time::Instant::now() < deadline,
            "expected the pending addition after the Index refresh, got {:?}",
            workbench.documents.position(7, 1)
        );
        std::thread::yield_now();
    }
}

#[test]
fn a_reverted_line_does_not_mark_the_adjacent_staged_hunk_as_unstaged() {
    let (mut workbench, state, _) = open_combined_project_diff();
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    let head = "old\ncontext\nseparator\nbefore\n";
    let index = "indexed\nchanged\nseparator\nbefore\n";
    let live = "indexed\ncontext\nseparator\nafter\n";
    publish_project_file(&mut workbench, &state, &unstaged, 7, index, live);
    workbench.render(&state, 100, 12).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &staged, 9, head, index);
    let frame = project_frame_with_deletion(&mut workbench, &state, "old");
    let (x, y) = hit(&frame, "indexed");
    assert_eq!(
        span_at(&frame, x - 1, y).base_style.as_deref(),
        Some("diff.added.staged")
    );
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "indexed");
    }
    assert!(command(&mut workbench, &state, "git.diff.stage-hunk").is_empty());
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(workbench.documents.position(7, 1), Some((3, 0)));
}

#[test]
fn a_deletion_only_in_the_index_is_reachable_through_its_visible_hunk() {
    let (mut workbench, state, _) = open_combined_project_diff();
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    let head = "first\nsep\na\nb\n";
    let index = "FIRST\nsep\nA\nextra\nb\n";
    let live = "FIRST\nsep\nA\nb\n";
    publish_project_file(&mut workbench, &state, &unstaged, 7, index, live);
    workbench.render(&state, 100, 12).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &staged, 9, head, index);
    let frame = project_frame_with_deletion(&mut workbench, &state, "first");
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "FIRST");
    }
    assert!(command(&mut workbench, &state, "git.diff.stage-hunk").is_empty());
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(workbench.documents.position(7, 1), Some((2, 0)));
    command(&mut workbench, &state, "git.diff.stage-hunk");
    let requests = workbench.documents.requests();
    let [DocumentRequest::Stage { request, .. }] = requests.as_slice() else {
        panic!("expected a stage request, got {requests:?}");
    };
    assert_eq!(
        zess_git::stage_changes(index, live, &request.changes).unwrap(),
        live
    );
}

#[test]
fn staging_an_indexed_line_advances_to_the_remaining_worktree_deletion() {
    for (index, start) in [
        ("indexed\nctx\nstaged-A\nB\nend\n", "indexed"),
        ("indexed\nctx\nB\nend\n", "indexed"),
        ("indexed\nctx\nB\nend\n", "A"),
    ] {
        let (mut workbench, state, _) = open_combined_project_diff();
        let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
        let head = "old\nctx\nA\nB\nend\n";
        let live = index.replace("B\n", "");
        publish_project_file(&mut workbench, &state, &unstaged, 7, index, &live);
        workbench.render(&state, 100, 12).unwrap();
        let [staged] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(&mut workbench, &state, &staged, 9, head, index);
        let frame = project_frame_with_deletion(&mut workbench, &state, "old");
        for kind in [MouseKind::Press, MouseKind::Release] {
            mouse(&mut workbench, &state, &frame, kind, start);
        }
        workbench.key("v", &state, 100).unwrap();
        assert!(command(&mut workbench, &state, "git.diff.stage-hunk").is_empty());
        assert!(workbench.documents.requests().is_empty());
        let (baseline, _) = workbench.active_git_baseline().unwrap();
        assert_eq!(baseline.view(BASELINE_VIEW).cursor().0, 3);
    }
}

#[test]
fn staging_only_context_clears_the_selection_and_advances_without_writing() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "old\ncontext\ntail\n",
        "new\ncontext\nadded\ntail\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "old");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, HunkMotion::Last.id());
    workbench.key("k", &state, 100).unwrap();
    workbench.key("v", &state, 100).unwrap();
    assert!(workbench.git_has_selection(&state));
    assert_eq!(workbench.documents.position(7, 1), Some((1, 0)));
    let effects = command(&mut workbench, &state, "git.diff.stage-hunk");
    assert!(effects.is_empty());
    assert!(workbench.documents.requests().is_empty());
    assert!(!workbench.git_has_selection(&state));
    assert_eq!(workbench.documents.position(7, 1), Some((2, 0)));
}

#[test]
fn stage_and_unstage_follow_the_selected_line_in_a_partially_staged_hunk() {
    for (keys, line, stage) in [
        (&["space", "g", "a"][..], "working", true),
        (&["space", "g", "u"], "indexed", false),
        (&["space", "a"], "indexed", false),
    ] {
        let (mut workbench, state, subscription) = open_combined_project_diff();
        let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
        let head = "original\nold\n";
        let index = "indexed\nold\n";
        let live = "indexed\nworking\n";
        publish_project_file(&mut workbench, &state, &unstaged, 7, index, live);
        workbench.render(&state, 100, 12).unwrap();
        let [staged] = comparison_reads(&workbench).try_into().unwrap();
        publish_staged_first_line(&mut workbench, &state, &staged, head, index);
        let frame = project_frame_with_deletion(&mut workbench, &state, "original");
        for (text, marker, background) in [
            ("original", "deleted.marker", "diff.deleted"),
            ("old", "deleted.marker", "diff.deleted"),
            ("indexed", "added.marker", "diff.added"),
            ("working", "added.marker", "diff.added"),
        ] {
            let (column, row) = hit(&frame, text);
            assert!(
                frame.rows[usize::from(row)].spans.iter().any(|span| {
                    span.text == "▊"
                        && span.style == marker
                        && span.base_style.as_deref() == Some(background)
                }),
                "{text} should have an unstaged marker"
            );
            let body = span_at(&frame, column + 1, row);
            assert_eq!(
                body.base_style.as_deref().unwrap_or(&body.style),
                background
            );
        }

        for kind in [MouseKind::Press, MouseKind::Release] {
            mouse(&mut workbench, &state, &frame, kind, line);
        }
        workbench.key("v", &state, 100).unwrap();
        let mut effects = Vec::new();
        for key in keys {
            effects.extend(workbench.key(key, &state, 100).unwrap());
        }
        let requests = workbench.documents.requests();
        if stage {
            assert!(effects.is_empty());
            let [
                DocumentRequest::Stage {
                    buffer_id: 7,
                    request,
                    ..
                },
            ] = requests.as_slice()
            else {
                panic!(
                    "the selected worktree line should produce one stage request, got {requests:?}"
                );
            };
            assert_eq!(
                zess_git::stage_changes(index, live, &request.changes).unwrap(),
                live
            );
        } else {
            assert!(requests.is_empty());
            assert_first_hunk_unstaged(&effects, subscription, &staged.3);
        }
    }
}

#[test]
fn toggling_a_cross_file_selection_chooses_the_direction_for_each_file() {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(
            &state,
            &["alpha.txt", "beta.txt"],
            &["beta.txt"],
            &["alpha.txt"],
        ),
        &[],
    );
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    let index = "old first\nkeep\nold second\n";
    let live = "new first\nkeep\nnew second\n";
    publish_project_file(&mut workbench, &state, &alpha, 7, index, live);
    project_frame_with_deletion(&mut workbench, &state, "old first");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    let beta = publish_staged_worktree(&mut workbench, &state, &beta, 8, "beta indexed\n");
    publish_staged_first_line(
        &mut workbench,
        &state,
        &beta,
        "before B\n",
        "beta indexed\n",
    );
    command(&mut workbench, &state, "git.diff.layout.split");
    let frame = project_frame_with_deletion(&mut workbench, &state, "before B");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "new second",
    );
    for kind in [MouseKind::Drag, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "indexed");
    }
    let effects = command(&mut workbench, &state, "diff.apply-selection");
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);
    assert!(!workbench.git_has_selection(&state));
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id: 7,
            request,
            ..
        },
    ] = requests.as_slice()
    else {
        panic!("only alpha.txt should have a stage request, got {requests:?}");
    };
    assert_eq!(
        zess_git::stage_changes(index, live, &request.changes).unwrap(),
        "old first\nkeep\nnew second\n"
    );
    assert_first_hunk_unstaged(&effects, subscription, &beta.3);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The combined layout shows staged and unstaged hunks alongside a reverted line so each visible row can be exercised against the corresponding comparison."
)]
fn project_diff_routes_visible_hunks_to_their_git_comparisons() {
    let (mut workbench, state, subscription) = open_combined_project_diff();
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(unstaged.2, DiffSide::Unstaged);
    let head = "old staged line\ncontext a\nold unstaged line\ncontext b\nreverted line\n";
    let index = "new staged line\ncontext a\nold unstaged line\ncontext b\nindex only line\n";
    let live = "new staged line\ncontext a\nnew unstaged line\ncontext b\nreverted line\n";
    publish_project_file(&mut workbench, &state, &unstaged, 7, index, live);
    workbench.render(&state, 100, 20).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(staged.2, DiffSide::Staged);
    publish_comparison(
        &mut workbench,
        &state,
        &staged,
        9,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: staged.3.clone(),
            baseline: head.into(),
            patch_revision: Some(7),
            hunks: vec![
                StagedHunk {
                    change: zess_git::LineChange {
                        original: 0..1,
                        modified: 0..1,
                    },
                    rows: PatchRow(3)..=PatchRow(4),
                },
                StagedHunk {
                    change: zess_git::LineChange {
                        original: 4..5,
                        modified: 4..5,
                    },
                    rows: PatchRow(8)..=PatchRow(9),
                },
            ],
        },
    );
    workbench.documents.requests();
    publish_project_snapshot(&mut workbench, &state, 9, DiffSide::Staged, index);
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame =
        project_frame_with_deletion_at_height(&mut workbench, &state, "old staged line", 20);
    let staged_row = hit(&frame, "new staged line").1;
    let unstaged_row = hit(&frame, "new unstaged line").1;
    let reverted_row = hit(&frame, "reverted line").1;
    assert!(staged_row < unstaged_row && unstaged_row < reverted_row);
    for (line, body, word) in [
        (
            "old staged line",
            "diff.deleted.staged",
            "diff.deleted.word.staged",
        ),
        (
            "new staged line",
            "diff.added.staged",
            "diff.added.word.staged",
        ),
        ("new unstaged line", "diff.added", "diff.added.word"),
    ] {
        let (x, y) = hit(&frame, line);
        assert_eq!(span_at(&frame, x + 1, y).style, word);
        assert_eq!(span_at(&frame, x + 5, y).style, format!("{body}.shared"));
        assert_eq!(span_at(&frame, x - 1, y).base_style.as_deref(), Some(body));
    }
    assert!(
        !frame.rows[usize::from(reverted_row)]
            .spans
            .iter()
            .any(|span| span.style.contains("marker"))
    );
    assert_eq!(
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .filter(|span| { span.style == "status.diff" && span.text.trim() == "note.txt" })
            .count(),
        1
    );
    assert!(
        !frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains("index only line"))
    );

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "new staged line",
    );
    for key in ["v", "j", "j", "space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(matches!(
        workbench.key("u", &state, 100).unwrap().as_slice(),
        [Effect::Command(CommandAction::ApplyPagePatch { subscription_id, request })]
            if *subscription_id == subscription && request.revision == 7
                && request.target == staged.3
                && request.rows == [PatchRow(3)..=PatchRow(4)]
    ));
    assert!(workbench.documents.requests().is_empty());
    command(&mut workbench, &state, "escape");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "new staged line",
    );
    for baseline in [false, true] {
        if baseline {
            workbench.key("k", &state, 100).unwrap();
        }
        assert_eq!(workbench.active_git_baseline().is_some(), baseline);
        assert!(matches!(
            command(&mut workbench, &state, "git.diff.unstage-hunk").as_slice(),
            [Effect::Command(CommandAction::ApplyPagePatch { subscription_id, request })]
                if *subscription_id == subscription && request.revision == 7
                    && request.target == staged.3
                    && request.rows == [PatchRow(3)..=PatchRow(4)]
        ));
    }
    let id = zess_protocol::RequestId(11);
    workbench.submit_git_project_patch(id);
    workbench.finish_git_command(
        zess_protocol::RequestId(10),
        Some(&zess_protocol::CommandOutcome::Applied),
    );
    assert!(workbench.active_git_baseline().is_some());
    workbench.finish_git_command(id, Some(&zess_protocol::CommandOutcome::Applied));
    let (baseline, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(baseline.view(BASELINE_VIEW).cursor(), (0, 0));
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "new unstaged line",
    );
    workbench.documents.requests();
    command(&mut workbench, &state, "git.diff.stage-hunk");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, request, .. }]
            if request.changes == [zess_git::LineChange { original: 2..3, modified: 2..3 }] && request.index == index_snapshot("note.txt", &"a".repeat(40), index).index
    ));

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "reverted line",
    );
    assert!(command(&mut workbench, &state, "git.diff.show-staged").is_empty());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 9);
    let staged_frame = workbench.render(&state, 100, 20).unwrap();
    hit(&staged_frame, "index only line");
    command(&mut workbench, &state, "git.diff.show-staged");
    let frame = workbench.render(&state, 100, 20).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "reverted line",
    );
    assert!(command(&mut workbench, &state, "git.diff.show-unstaged").is_empty());
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    let unstaged_frame = workbench.render(&state, 100, 20).unwrap();
    assert!(hit(&unstaged_frame, "index only line").1 < hit(&unstaged_frame, "reverted line").1);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:note.txt")
    );
}

fn project_headers(frame: &Frame) -> Vec<&str> {
    frame
        .rows
        .iter()
        .flat_map(|row| &row.spans)
        .filter(|span| span.style == "status.diff")
        .map(|span| span.text.trim_end())
        .collect()
}

#[test]
fn file_headers_use_the_document_status_format_until_save_is_acknowledged() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    command(&mut workbench, &state, "quit");
    // Keep the cursor on the same display row when narrowing the pane.
    command(&mut workbench, &state, "git.diff.layout.unified");
    state.text_options = json!({"soft-wrap": false});
    let mut catalog = workbench.editor.catalog().unwrap().clone();
    catalog.status.builtin_statuslines.insert("default".into());
    catalog
        .status
        .status_formats
        .insert("modified".into(), " !".into());
    workbench.set_catalog(catalog);
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 7,
                version: 2,
                modified: true,
                readonly: false,
                language: None,
                path: None,
                text: "alpha edited\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();

    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(project_headers(&frame), ["alpha.txt !", "beta.txt"]);
    let mut catalog = workbench.editor.catalog().unwrap().clone();
    catalog
        .status
        .view_options
        .insert("text".into(), json!({"status-formats":{"modified":" •"}}));
    workbench.set_catalog(catalog);
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(project_headers(&frame), ["alpha.txt •", "beta.txt"]);
    let status = frame
        .rows
        .last()
        .unwrap()
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    assert!(status.contains("alpha.txt •"));

    command(&mut workbench, &state, "write");
    let [
        DocumentRequest::Save {
            buffer_id: 7,
            sequence,
            version,
            ..
        },
    ] = workbench.documents.requests()[..]
    else {
        panic!("only the modified file should have a pending save")
    };
    let narrow = workbench.render(&state, 9, 18).unwrap();
    assert_eq!(project_headers(&narrow), ["alpha.t •", "beta.txt"]);

    workbench
        .apply_document(
            DocumentEvent::Saved {
                buffer_id: 7,
                sequence,
                version,
            },
            &state,
        )
        .unwrap();
    let saved = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(project_headers(&saved), ["alpha.txt", "beta.txt"]);
}

#[test]
fn switching_to_the_index_hides_the_unsaved_worktree_marker() {
    let (mut workbench, state, _) = open_explicit_staged_comparison(true);
    command(&mut workbench, &state, "git.diff.show-unstaged");
    command(&mut workbench, &state, "insert");
    workbench.paste("unsaved ", &state).unwrap();
    command(&mut workbench, &state, "escape");
    let live = workbench.render(&state, 100, 20).unwrap();
    assert_eq!(project_headers(&live), ["[Unstaged] note.txt [+]"]);

    command(&mut workbench, &state, "git.diff.show-staged");
    let staged = workbench.render(&state, 100, 20).unwrap();
    assert_eq!(project_headers(&staged), ["[Staged] note.txt"]);
    command(&mut workbench, &state, "git.diff.show-unstaged");
    let live = workbench.render(&state, 100, 20).unwrap();
    assert_eq!(project_headers(&live), ["[Unstaged] note.txt [+]"]);
}

#[test]
fn an_updated_git_status_keeps_the_project_diffs_unsaved_worktree_text() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &unstaged, 7, "base\n", "on disk\n");
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "on disk");
    command(&mut workbench, &state, "insert");
    workbench.paste("unsaved ", &state).unwrap();
    command(&mut workbench, &state, "escape");
    assert_eq!(workbench.documents.modified(7), Some(true));

    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        unstaged.0,
        generation,
        git_worktree_snapshot(&state, &["note.txt"], &["note.txt"], &[]),
        &[],
    );
    let git = workbench.git.as_ref().unwrap();
    assert!(
        git.pages
            .git_sidebar_selection_has_changes(DiffSide::Staged)
    );
    assert!(
        !git.pages
            .git_sidebar_selection_has_changes(DiffSide::Unstaged)
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "unsaved on disk");

    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        unstaged.0,
        generation,
        git_worktree_snapshot(&state, &[], &[], &[]),
        &[],
    );
    assert!(
        workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .primary_item()
            .is_none()
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "unsaved on disk");
}

fn open_file_comparison() -> (Workbench, SessionSnapshot, DocumentPane, u64) {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    command(&mut workbench, &state, "git.diff");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot("note.txt", "index", "old"),
        },
    );
    assert!(workbench.active_git_comparison());
    (workbench, state, pane, read.0)
}

#[test]
fn writing_from_the_baseline_cannot_save_or_close_the_worktree_document() {
    let (mut workbench, state, _, _) = open_file_comparison();
    workbench.render(&state, 120, 16).unwrap();
    command(&mut workbench, &state, "focus-left");
    assert!(workbench.active_git_baseline().is_some());
    for name in ["write", "write-quit"] {
        let error = workbench
            .native(name, Value::Null, &state, &mut Vec::new())
            .unwrap_err();
        assert_eq!(error.to_string(), "buffer is read-only");
    }
    assert!(workbench.documents.requests().is_empty());
    assert!(workbench.active_git_baseline().is_some());
}

#[test]
fn writing_and_quitting_the_commit_message_preserves_the_file_comparison() {
    let (mut workbench, mut state, pane, _) = open_file_comparison();

    open_commit_message(&mut workbench, &mut state);
    write_and_quit_commit_message(&mut workbench, &state);

    assert_eq!(workbench.active_document(&state), Some(pane));
    assert!(workbench.active_git_comparison());
}

#[test]
fn a_file_comparison_received_while_editing_a_commit_appears_after_the_message_closes() {
    let (mut workbench, mut state, pane) = workbench_with_a_modified_document();
    state.styles = diff_styles();
    command(&mut workbench, &state, "git.diff");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    open_commit_message(&mut workbench, &mut state);

    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot("note.txt", "index", "baseline\n"),
        },
    );
    hit(
        &workbench.render(&state, 100, 12).unwrap(),
        "Commit subject",
    );
    write_and_quit_commit_message(&mut workbench, &state);

    let frame = project_frame_with_deletion(&mut workbench, &state, "baseline");
    hit(&frame, "worktree");
    assert_eq!(workbench.active_document(&state), Some(pane));
}

#[test]
fn editing_and_saving_a_commit_message_returns_to_the_stack_manager() {
    let (mut workbench, mut state, _) = workbench_with_a_modified_document();
    modal_diff_bindings(&mut workbench);
    command(&mut workbench, &state, "stack.open-manager");
    hit(&workbench.render(&state, 100, 12).unwrap(), "Stack Manager");
    open_commit_message(&mut workbench, &mut state);
    assert!(
        workbench
            .apply_request(
                HostRequest::OpenBuffer {
                    kind: "files".into(),
                    argument: Value::Null,
                    focus: false,
                },
                &state,
            )
            .is_err()
    );

    for key in ["i", "X", "Esc"] {
        workbench.key(key, &state, 100).unwrap();
    }
    hit(
        &workbench.render(&state, 100, 12).unwrap(),
        "XCommit subject",
    );
    while let [
        DocumentRequest::Edit {
            buffer_id: 9,
            sequence,
            base_version,
            ..
        }
        | DocumentRequest::History {
            buffer_id: 9,
            sequence,
            base_version,
            ..
        },
    ] = workbench.documents.requests()[..]
    {
        workbench
            .apply_document(
                DocumentEvent::Applied {
                    buffer_id: 9,
                    sequence,
                    version: base_version + 1,
                    modified: true,
                },
                &state,
            )
            .unwrap();
    }
    write_and_quit_commit_message(&mut workbench, &state);

    hit(&workbench.render(&state, 100, 12).unwrap(), "Stack Manager");
}

#[test]
fn quitting_a_file_comparison_preserves_its_document_layer() {
    let (mut workbench, state, pane, subscription) = open_file_comparison();
    let layer = workbench.stack_top(pane.view_id).unwrap();
    assert!(command(&mut workbench, &state, "quit").is_empty());
    assert_eq!(workbench.active_document(&state), Some(pane));
    assert_eq!(workbench.stack_top(pane.view_id), Some(layer));
    assert!(!workbench.active_git_comparison());
    assert!(!workbench.git_sidebar_subscription(subscription));
}

#[test]
fn the_file_gutter_reuses_the_project_diff_after_switching_documents() {
    let state = SessionSnapshot {
        workspace_root: r"C:\repo".into(),
        buffers: [(7, r"C:\repo\nested\review.txt"), (8, r"C:\repo\other.txt")]
            .map(|(id, path)| zess_protocol::BufferSummary {
                id,
                kind: BufferKind::Text {
                    path: Some(path.into()),
                },
                modified: false,
                deleted: false,
                language: zess_protocol::LanguageCapabilities::default(),
                diagnostics: None,
            })
            .into(),
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "git.sidebar",
        "Toggle Git sidebar",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    workbench.set_catalog(registry.binding_catalog());
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["nested/review.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &read, 7, "before\n", "after\n");
    project_frame_with_deletion(&mut workbench, &state, "before");
    command(&mut workbench, &state, "focus-right");
    command(&mut workbench, &state, "quit");

    let render_mark = |workbench: &mut Workbench| {
        let frame = workbench.render(&state, 100, 12).unwrap();
        let (_, row) = hit(&frame, "after");
        let column = u16::try_from(document_column(workbench, &frame))
            .expect("the editor area begins within the terminal width");
        assert_eq!(span_at(&frame, column, row).style, "diff.added.gutter");
        assert!(comparison_reads(workbench).is_empty());
    };
    render_mark(&mut workbench);

    command(&mut workbench, &state, "buffer-next");
    workbench.render(&state, 100, 12).unwrap();
    let [other] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(other.3.path, "other.txt");
    command(&mut workbench, &state, "buffer-previous");
    render_mark(&mut workbench);

    command(&mut workbench, &state, "vsplit");
    command(&mut workbench, &state, "buffer-next");
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 3);
    render_mark(&mut workbench);

    let baseline = GitComparison::Unstaged {
        target: other.3.clone(),
        baseline: index_snapshot(&other.3.path, "other", "old other\n"),
    };
    publish_comparison(&mut workbench, &state, &other, 8, baseline.clone());
    publish_git_update(
        &mut workbench,
        &state,
        other.0,
        other.1,
        ResourceUpdateKind::Page,
        vec![HostRequest::RefreshGitGutter],
        None,
    );
    let [active] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(active.3.path, "other.txt");
    publish_comparison(&mut workbench, &state, &active, 8, baseline);
    let [inactive] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(inactive.3.path, "nested/review.txt");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The same comparison is rendered split and unified, then exercised by row so styling, cursor, and commands can be checked against the visible source."
)]
fn unified_git_comparison_routes_removed_and_current_rows_to_their_source() {
    let pane = DocumentPane {
        view_id: 1,
        buffer_id: 7,
    };
    let state = SessionSnapshot {
        styles: diff_styles(),
        workspace_root: "/repo".into(),
        editor_options: zess_plugin::EditorOptions {
            mouse: true,
            ..Default::default()
        },
        buffers: vec![zess_protocol::BufferSummary {
            id: pane.buffer_id,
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
        panes: Some(DocumentPanes::new(pane.view_id, pane.buffer_id)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    command(&mut workbench, &state, "git.diff");
    let requests = comparison_reads(&workbench);
    let [request] = requests.as_slice() else {
        panic!("expected one Git comparison for the current file");
    };
    let (_, _, side, target, _) = request;
    assert_eq!(*side, DiffSide::Unstaged);
    assert_eq!(target.path, "note.txt");
    publish_comparison(
        &mut workbench,
        &state,
        request,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: target.clone(),
            baseline: index_snapshot(
                "note.txt",
                &"a".repeat(40),
                "intro\n-before\ncontext\nremoved only\nlast\n",
            ),
        },
    );
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: pane.buffer_id,
                version: 1,
                modified: false,
                readonly: false,
                language: None,
                path: None,
                text: "intro\n+after\ncontext\nlast\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !workbench.poll_git_comparison() {
        assert!(
            std::time::Instant::now() < deadline,
            "Git comparison did not finish"
        );
        std::thread::yield_now();
    }
    let split = workbench.render(&state, 100, 18).unwrap();
    let (before_column, before_row) = hit(&split, "before");
    let (after_column, after_row) = hit(&split, "after");
    assert!(before_column < after_column);
    assert_eq!(before_row, after_row);
    assert_solid_diff_line(&split, "-before", after_column - 6, "diff.deleted");
    assert_solid_diff_line(&split, "+after", split.width, "diff.added");
    let (last_column, last_row) = hit(&split, "last");
    assert_eq!(last_column + 1, after_column);
    assert_eq!(span_at(&split, last_column - 2, last_row).style, "linenr");
    assert!(span_at(&split, last_column, last_row).style.is_empty());
    let narrow = workbench.render(&state, 18, 18).unwrap();
    assert_solid_diff_line(&narrow, "removed only", narrow.width, "diff.deleted");

    let mut effects = Vec::new();
    workbench
        .command(
            zess_plugin::CommandInvocation {
                name: "git.diff.layout.toggle".into(),
                argument: None,
            },
            &state,
            &mut effects,
        )
        .unwrap();
    assert!(effects.is_empty());
    let frame = workbench.render(&state, 100, 18).unwrap();
    let (before_column, before_row) = hit(&frame, "before");
    let (after_column, after_row) = hit(&frame, "after");
    assert_eq!(before_column, after_column);
    assert_eq!(before_row + 1, after_row);
    assert_eq!(hit(&frame, "context").1, after_row + 1);
    assert_eq!(hit(&frame, "removed only").1, after_row + 2);
    assert_eq!(hit(&frame, "last").1, after_row + 3);
    assert_solid_diff_line(&frame, "-before", frame.width, "diff.deleted");
    assert_solid_diff_line(&frame, "+after", frame.width, "diff.added");
    for key in ["space", "g", "s"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let split = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(hit(&split, "before").1, hit(&split, "after").1);
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = workbench.render(&state, 100, 18).unwrap();
    command(&mut workbench, &state, "focus-left");
    let focused = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(focused.cursor.map(|(_, row)| row), Some(before_row));
    for (on_screen, key, copied) in [
        ("moved only", "s", "removed"),
        ("moved only", "l", "note.txt:4:3"),
        ("after", "l", "note.txt:2:2"),
        ("after", "p", "note.txt"),
    ] {
        mouse(&mut workbench, &state, &frame, MouseKind::Press, on_screen);
        assert!(workbench.key("ctrl-y", &state, 100).unwrap().is_empty());
        let effects = workbench.key(key, &state, 100).unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::ClipboardWrite { primary: false, text } if text == copied
        )));
    }
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "before");
    for key in ["v", "l", "l", "space"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let selected = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(
        span_at(&selected, before_column, before_row).style,
        "diff.deleted.selected"
    );
    assert!(
        workbench
            .key("y", &state, 100)
            .unwrap()
            .iter()
            .any(|effect| {
                matches!(effect, Effect::ClipboardWrite { primary: false, text } if text == "bef")
            })
    );
    assert!(matches!(
        command(&mut workbench, &state, "delete").as_slice(),
        [Effect::Notice(message)] if message == "buffer is read-only"
    ));
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(
        workbench.documents.text(pane.buffer_id).unwrap().text(),
        "intro\n+after\ncontext\nlast\n"
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "before");
    workbench.key("v", &state, 100).unwrap();
    command(&mut workbench, &state, "diff.apply-selection");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { request, .. }] if request.changes == [zess_git::LineChange { original: 1..2, modified: 1..2 }]
    ));
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "fter");
    command(&mut workbench, &state, "focus-left");
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "context");
    command(&mut workbench, &state, "delete");
    assert_eq!(
        workbench.documents.text(pane.buffer_id).unwrap().text(),
        "intro\n+after\nontext\nlast\n"
    );
}

#[test]
fn a_combined_diff_keeps_the_head_comparison_until_both_comparisons_include_the_edit() {
    let (mut workbench, state, _) = open_combined_project_diff();
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    let head = "original\ncontext\nlast\n";
    let index = "indexed\ncontext\nlast\n";
    let live = "working\ncontext\nchanged\n";
    publish_project_file(&mut workbench, &state, &unstaged, 7, index, live);
    workbench.render(&state, 100, 12).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_staged_first_line(&mut workbench, &state, &staged, head, index);
    command(&mut workbench, &state, "git.diff.layout.unified");
    let before = project_frame_with_deletion(&mut workbench, &state, "original");
    mouse(&mut workbench, &state, &before, MouseKind::Press, "working");
    command(&mut workbench, &state, "select-lines");
    command(&mut workbench, &state, "delete");
    assert_eq!(
        workbench.documents.text(7).unwrap().text(),
        "context\nchanged\n"
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(hit(&frame, "original"), hit(&before, "original"));
        if hit(&frame, "context").1 < hit(&before, "context").1 {
            break;
        }
        hit(&frame, "working");
        assert!(std::time::Instant::now() < deadline);
        workbench.poll_git_comparison();
        std::thread::yield_now();
    }
}
