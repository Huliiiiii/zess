use super::*;

#[test]
fn the_command_prompt_can_stage_selected_files_without_a_key_binding() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let mut registry = Registry::<()>::default();
    for (mode, key, name) in [
        ("normal", ":", "command-prompt"),
        ("prompt", "Enter", "prompt.submit"),
    ] {
        registry.register_action(
            name,
            name,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding("global", mode, &[key], name);
    }
    registry.scoped_buffer_command(
        "git.sidebar.stage",
        "Stage selected files",
        zess_plugin::CommandScope::focused(&["git-sidebar-unstaged"]),
        "git-sidebar",
        "stage",
    );
    workbench.set_catalog(registry.binding_catalog());

    for key in ":git.sidebar.st".chars() {
        workbench.key(&key.to_string(), &state, 100).unwrap();
    }
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert!(
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains("Stage selected files"))
    );
    let effects = workbench.key("Enter", &state, 100).unwrap();
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Command(CommandAction::Invoke {
            target: CommandTarget::Page { input, .. },
            name,
            ..
        }) if name == "git.sidebar.stage" && input.selection.primary.as_deref() == Some("file:alpha.txt")
    )));
}

#[test]
fn unstaging_an_unstaged_hunk_keeps_the_cursor_and_viewport() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "first\ncontext\nsecond\nafter\ntail\n",
        "new first\ncontext\nnew second\nafter\ntail\n",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    project_frame_with_deletion(&mut workbench, &state, "first");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let before = workbench.render(&state, 100, 8).unwrap();
    let position = workbench.documents.position(7, 1).unwrap();
    let effects = command(&mut workbench, &state, "git.diff.unstage-hunk");
    assert_eq!(workbench.documents.position(7, 1), Some(position));
    let after = workbench.render(&state, 100, 8).unwrap();
    assert_eq!(after.cursor, before.cursor);
    assert_eq!(hit(&after, "new second"), hit(&before, "new second"));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Command(_)))
    );
    assert!(workbench.documents.requests().is_empty());
}

#[test]
fn staging_disjoint_selections_keeps_the_gap_when_the_cursor_is_on_context() {
    use zess_protocol::{TextRange, workspace_view::DocumentViewState};

    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "before\nkeep\nother\nkeep2\nold\ncontext\n",
        "a\nkeep\nb\nkeep2\nc\ncontext\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "before");
    command(&mut workbench, &state, "focus-right");
    let pane = workbench.active_pane().unwrap();
    workbench
        .documents
        .restore_view(
            pane.buffer_id,
            pane.view_id,
            &DocumentViewState {
                ranges: vec![
                    TextRange { anchor: 0, head: 1 },
                    TextRange {
                        anchor: 15,
                        head: 18,
                    },
                ],
                primary: 1,
                mode: "select".into(),
                scroll: 0,
                horizontal_scroll: 0,
                wrapped_anchor: None,
            },
        )
        .unwrap();
    for key in ["space", "g", "a"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id: 7,
            request,
            ..
        },
    ] = requests.as_slice()
    else {
        panic!("the disjoint selections should produce one stage request");
    };
    assert_eq!(
        request.changes,
        [
            zess_git::LineChange {
                original: 0..1,
                modified: 0..1
            },
            zess_git::LineChange {
                original: 4..5,
                modified: 4..5
            },
        ]
    );
}

#[test]
fn selecting_a_shifted_line_stages_only_its_aligned_replacement_in_a_combined_diff() {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["note.txt"];
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &files, &files, &files),
        &[],
    );
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    // These staged edits consume the combined view's shared alignment budget
    // before it reaches the selected replacement.
    let prefix = |value: &str| {
        let pair = format!("{}\n", value.repeat(255)).repeat(2);
        let mut text = String::new();
        for i in 0..4 {
            write!(text, "context {i}\n{pair}").unwrap();
        }
        text
    };
    let old = "context\nfirst(old)\npadding\nsecond(old)\n";
    let head = format!("removed\n{}{old}", prefix("a"));
    let index = format!("{}{old}", prefix("b"));
    let current = format!("{}context\nfirst(new)\nsecond(new)\nextra\n", prefix("b"));
    publish_project_file(&mut workbench, &state, &unstaged, 7, &index, &current);
    workbench.render(&state, 100, 28).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &staged, 9, &head, &index);
    let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "removed", 100);
    assert_eq!(hit(&frame, "padding").1, hit(&frame, "second(new)").1);
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "second(new)");
    }
    workbench.key("v", &state, 100).unwrap();
    for key in ["space", "g", "a"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id: 7,
            request,
            ..
        },
    ] = requests.as_slice()
    else {
        panic!("the selected line should stage one replacement");
    };
    assert_eq!(
        zess_git::stage_changes(&index, &current, &request.changes).unwrap(),
        format!("{}context\nfirst(old)\npadding\nsecond(new)\n", prefix("b"))
    );
}

#[test]
fn project_diff_aligns_reindented_lines_without_changing_the_staged_range() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "let (removed, id) =\n    if ready {\n        read(id);\n    };\n",
        "let (id) = if ready {\n    read(id);\n};\n",
    );
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = project_frame_with_deletion(&mut workbench, &state, "let (removed, id)");
    let (x, y) = hit(&frame, "removed");
    assert_diff_background(&frame, x, y, "diff.deleted.word");
    let (x, y) = hit(&frame, "if ready");
    assert_diff_background(&frame, x, y, "diff.deleted");
    let (x, y) = hit(&frame, "read(id)");
    assert_eq!(y, hit(&frame, "let (id)").1 + 1);
    for column in x - 8..x - 4 {
        assert_diff_background(&frame, column, y, "diff.deleted.word");
    }
    assert_diff_background(&frame, x - 1, y, "diff.deleted");
    assert_diff_background(&frame, x, y, "diff.deleted");
    assert_diff_background(&frame, x - 4, y + 1, "diff.added");
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::Press,
                column: x - 4,
                row: y + 1,
            },
            &state,
            frame.width,
            frame.height,
        )
        .unwrap();
    let pane = workbench.active_pane().unwrap();
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((1, 4)));
    command(&mut workbench, &state, "git.diff.layout.toggle");
    let split = workbench.render(&state, 120, 12).unwrap();
    let (_, row) = hit(&split, "read(id)");
    let text: String = split.rows[usize::from(row)]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert_eq!(text.matches("read(id)").count(), 2);
    mouse(&mut workbench, &state, &split, MouseKind::Press, "read(id)");
    workbench.key("g", &state, 120).unwrap();
    let effects = workbench.key("space", &state, 120).unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::DocumentJump {
            action: CommandAction::OpenComparisonSource { line: 1, .. },
            ..
        }]
    ));
    command(&mut workbench, &state, "focus-right");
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
        panic!("expected a stage request for the reindented hunk")
    };
    assert_eq!(
        request.changes,
        [zess_git::LineChange {
            original: 0..4,
            modified: 0..3
        }]
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The split and replacement share one workspace so each snapshot can be checked at the moment its last view closes."
)]
fn a_split_keeps_the_replaced_staged_snapshot_until_the_split_closes() {
    let mut state = SessionSnapshot::default();
    state.workspace.buffers.push(7);
    state.workspace.current = Some(7);
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    workbench.documents.open(7);
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 7,
                version: 1,
                modified: false,
                readonly: false,
                language: None,
                path: None,
                text: "workspace\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Staged,
        &["note.txt"],
    );
    let first = request_explicit_index(&mut workbench, &state);
    show_project_file(&mut workbench, &state, &first, 8, "base\n", "first index\n");
    assert!(workbench.retire_unused_git_documents(&state).is_empty());
    assert_eq!(
        workbench
            .workspace_view(&state)
            .text_panes
            .unwrap()
            .active()
            .buffer_id,
        7
    );
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    let (_, split) = workbench.panes.as_mut().unwrap().split(Axis::Vertical);
    assert_eq!(split.buffer_id, 8);
    workbench.panes.as_mut().unwrap().focus(1);

    workbench.invalidate_git_sidebar_comparison(None);
    workbench.refresh_open_git_project(&state);
    let [refreshed] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &refreshed,
        9,
        "updated base\n",
        "new index\n",
    );
    assert!(workbench.retire_unused_git_documents(&state).is_empty());
    assert_eq!(workbench.documents.text(8).unwrap().text(), "first index\n");
    assert!(workbench.close_pane(split.view_id));
    assert!(matches!(
        workbench.retire_unused_git_documents(&state).as_slice(),
        [Effect::Command(CommandAction::ClosePageDocument {
            buffer_id: 8,
            force: false
        })]
    ));
    assert!(workbench.documents.text(8).is_none());
    assert!(workbench.documents.text(9).is_some());

    command(&mut workbench, &state, "quit");
    assert!(matches!(
        workbench.retire_unused_git_documents(&state).as_slice(),
        [Effect::Command(CommandAction::ClosePageDocument {
            buffer_id: 9,
            force: false
        })]
    ));
    assert!(workbench.documents.text(9).is_none());
    assert_eq!(workbench.documents.text(7).unwrap().text(), "workspace\n");
    assert!(workbench.documents.requests().is_empty());

    publish_comparison(
        &mut workbench,
        &state,
        &refreshed,
        10,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: refreshed.3.clone(),
            baseline: "base\n".into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    assert!(matches!(
        workbench.retire_unused_git_documents(&state).as_slice(),
        [Effect::Command(CommandAction::ClosePageDocument {
            buffer_id: 10,
            force: false
        })]
    ));
    assert!(workbench.documents.requests().is_empty());
}

#[test]
fn staging_the_only_hunk_keeps_the_cursor_in_the_editable_worktree() {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["a.txt"];
    let before = git_worktree_snapshot(&state, &files, &[], &files);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        before.clone(),
        &[],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let context = "unchanged\n".repeat(30);
    let old = format!("{context}old ending\n");
    let new = format!("{context}new ending\n");
    publish_project_file(&mut workbench, &state, &read, 7, &old, &new);
    let frame = project_frame_with_deletion(&mut workbench, &state, "old ending");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "new ending",
    );
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 30);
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
        panic!("the last hunk should produce a stage request");
    };
    let written = index_snapshot("a.txt", "written", &new);
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                snapshot: written.clone(),
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &files, &files, &[]),
                    Some(&before),
                )),
            },
            &state,
        )
        .unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(staged.2, DiffSide::Staged);
    publish_index_blob(&mut workbench, &state, &staged, 9, &old, &written);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_git_comparison();
        let frame = workbench.render(&state, 100, 12).unwrap();
        if frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.style == "added.marker.staged")
        {
            assert_eq!(frame.cursor.unwrap().1, hit(&frame, "new ending").1);
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 30);
    assert!(!workbench.documents.text(7).unwrap().readonly());
}

#[test]
fn staging_the_last_hunk_of_a_file_advances_to_the_next_unstaged_file() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["a.txt", "b.txt", "c.txt"];
    let before = git_worktree_snapshot(&state, &files, &["b.txt"], &["a.txt", "c.txt"]);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        before.clone(),
        &[],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    command(&mut workbench, &state, "git.diff.layout.unified");
    show_project_file(&mut workbench, &state, &read, 7, "old a\n", "new a\n");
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
        panic!("expected a stage request")
    };
    let written = index_snapshot("a.txt", "written", "new a\n");
    let after = git_worktree_snapshot(&state, &files, &["a.txt", "b.txt"], &["c.txt"]);
    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        after.clone(),
        &["a.txt"],
    );
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                snapshot: written,
                git_worktree: Ok(git_stage_update(after, Some(&before))),
            },
            &state,
        )
        .unwrap();
    workbench.poll_git_comparison();
    let frame = workbench.render(&state, 100, 20).unwrap();
    assert!(hit(&frame, "old a").1 < hit(&frame, "new a").1);
    let reads = comparison_reads(&workbench);
    let next = reads.iter().find(|read| read.3.path == "c.txt").unwrap();
    assert_eq!(next.2, DiffSide::Unstaged);
    publish_project_file(
        &mut workbench,
        &state,
        next,
        9,
        "heading\nold c\n",
        "heading\nnew c\n",
    );
    let moved = project_frame_with_deletion_at_height(&mut workbench, &state, "old c", 20);
    assert_eq!(hit(&moved, "new a").1, hit(&frame, "new a").1);
    let cursor_row = moved.cursor.unwrap().1;
    assert_eq!(cursor_row, hit(&moved, "new c").1);
    assert!((5..14).contains(&cursor_row));
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 9);
    assert_eq!(workbench.documents.position(9, 1).unwrap().0, 1);
}

#[test]
fn selecting_current_lines_after_a_deletion_only_stages_the_selected_addition() {
    use std::{
        fs,
        process::{Command, Output},
    };
    use zess_platform::{CancellationToken, ProcessRunner, ProcessSpec, SystemProcessRunner};

    struct Execute;
    impl zess_git::Execution for Execute {
        fn environment(&self, name: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
            SystemProcessRunner.environment(name)
        }

        fn check(&self) -> anyhow::Result<()> {
            Ok(())
        }

        fn output(&self, command: &ProcessSpec) -> anyhow::Result<Output> {
            self.output_with_input(command, &[])
        }

        fn output_with_input(&self, command: &ProcessSpec, input: &[u8]) -> anyhow::Result<Output> {
            SystemProcessRunner
                .output(command, Some(input), &CancellationToken::new())
                .map_err(zess_platform::ProcessError::into_cause)
        }
    }

    let workspace = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(workspace.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    git(&["init", "--quiet"]);
    git(&["config", "core.autocrlf", "false"]);
    let path = workspace.path().join("note.txt");
    fs::write(&path, "header\nremoved\nmiddle\ntail\n").unwrap();
    git(&["add", "note.txt"]);
    let current = "header\nmiddle\nadded\ntail\n";
    fs::write(&path, current).unwrap();

    let repository = zess_git::Repository::open(workspace.path()).unwrap();
    let zess_git::ComparisonContent::Text(baseline) =
        repository.index_snapshot(&path, &Execute).unwrap()
    else {
        panic!("the indexed text file should have a text snapshot");
    };
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        7,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline,
        },
    );
    workbench.documents.requests();
    publish_project_snapshot(&mut workbench, &state, 7, read.2, current);
    project_frame_with_deletion(&mut workbench, &state, "removed");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, HunkMotion::Last.id());
    for key in ["v", "k"] {
        workbench.key(key, &state, 100).unwrap();
    }
    command(&mut workbench, &state, "git.diff.stage-hunk");
    let [
        DocumentRequest::Stage {
            buffer_id: 7,
            request,
            ..
        },
    ]: [DocumentRequest; 1] = workbench.documents.requests().try_into().unwrap()
    else {
        panic!("the selection should produce a single stage request");
    };
    assert_eq!(
        request.changes,
        [zess_git::LineChange {
            original: 3..3,
            modified: 2..3
        }]
    );
    repository
        .stage_document_lines(&path, current, request.index, &request.changes, &Execute)
        .unwrap();
    assert_eq!(
        git(&["show", ":note.txt"]),
        b"header\nremoved\nmiddle\nadded\ntail\n"
    );
}

#[test]
fn a_staged_deletion_in_a_combined_diff_does_not_claim_the_next_context_line() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["note.txt"];
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &files, &files, &files),
        &[],
    );
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    let index = "header\nmiddle\ntail\n";
    publish_project_file(
        &mut workbench,
        &state,
        &unstaged,
        7,
        index,
        "header\nmiddle\nadded\ntail\n",
    );
    workbench.render(&state, 100, 20).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &staged,
        9,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: staged.3.clone(),
            baseline: "header\nremoved\nmiddle\ntail\n".into(),
            patch_revision: Some(7),
            hunks: vec![StagedHunk {
                change: zess_git::LineChange {
                    original: 1..2,
                    modified: 1..1,
                },
                rows: PatchRow(4)..=PatchRow(4),
            }],
        },
    );
    publish_project_snapshot(&mut workbench, &state, 9, DiffSide::Staged, index);
    project_frame_with_deletion(&mut workbench, &state, "removed");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, HunkMotion::Last.id());
    command(&mut workbench, &state, "move-up");
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 1);
    let effects = command(&mut workbench, &state, "git.diff.unstage-hunk");
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Command(_)))
    );
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 1);
    command(&mut workbench, &state, HunkMotion::Last.id());
    for key in ["v", "k"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(
        workbench.git_selection_side(&state),
        Some(DiffSide::Unstaged)
    );
}

#[test]
fn staging_the_active_file_preserves_its_caret_and_the_other_comparisons() {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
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
        DiffSide::Unstaged,
        &["alpha.txt", "beta.txt"],
    );
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha old\n",
        "alpha new\nsecond alpha line\n",
    );
    let _ = project_frame_with_deletion_at_height(&mut workbench, &state, "alpha old", 20);
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &beta, 8, "beta old\n", "beta new\n");
    let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "beta old", 20);

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "second alpha line",
    );
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 1);
    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(
            &state,
            &["alpha.txt", "beta.txt"],
            &["alpha.txt"],
            &["beta.txt"],
        ),
        &["alpha.txt"],
    );
    let [live] = comparison_reads(&workbench).try_into().unwrap();
    let staged = publish_staged_worktree(
        &mut workbench,
        &state,
        &live,
        7,
        "alpha new\nsecond alpha line\n",
    );
    assert_eq!(staged.3, alpha.3);
    publish_project_file(
        &mut workbench,
        &state,
        &staged,
        9,
        "alpha old\n",
        "alpha new\nsecond alpha line\n",
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_git_comparison();
        let frame = workbench.render(&state, 100, 20).unwrap();
        assert!(hit(&frame, "second alpha line").1 < hit(&frame, "beta new").1);
        if workbench.git_cursor_hunk(&state).is_some() {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(project_pane(&workbench).buffer_id, 7);
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 1);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn staging_a_deletion_from_the_gutter_moves_to_the_next_deletion() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    workbench.render(&state, 100, 18).unwrap();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let path = &read.3.path;
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot(path, "initial", "first\nworktree\nlast\n"),
        },
    );
    wait_for_file_gutter(&mut workbench, &state, pane);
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
        panic!("expected a stage request")
    };
    let written = index_snapshot(path, "written", "worktree\nlast\n");
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                snapshot: written,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &[path], &[path], &[path]),
                    None,
                )),
            },
            &state,
        )
        .unwrap();
    assert_eq!(
        workbench
            .documents
            .position(buffer_id, pane.view_id)
            .unwrap()
            .0,
        1
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The scenario interleaves stage receipts and delayed comparison replies for one path so it can detect a regression to an older Index baseline."
)]
fn delayed_comparisons_and_replayed_stage_receipts_keep_the_current_index_baseline() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    workbench.render(&state, 100, 18).unwrap();
    let [initial] = comparison_reads(&workbench).try_into().unwrap();
    let target = &initial.3;
    let baseline = index_snapshot(&target.path, "initial", "current\n");
    publish_comparison(
        &mut workbench,
        &state,
        &initial,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: target.clone(),
            baseline: baseline.clone(),
        },
    );
    wait_for_file_gutter(&mut workbench, &state, pane);
    command(&mut workbench, &state, "diff.apply-selection");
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
        panic!("the modified document should stage against its published Index");
    };
    assert_eq!(
        (*buffer_id, &request.index),
        (pane.buffer_id, &baseline.index)
    );

    let (sidebar, generation) = open_git_sidebar(&mut workbench, &state);
    publish_git_update(
        &mut workbench,
        &state,
        sidebar,
        generation,
        ResourceUpdateKind::Page,
        vec![HostRequest::Action {
            name: "git.open-comparison".into(),
            argument: json!({ "side": "unstaged", "path": &target.path }),
        }],
        None,
    );
    let [earlier] = comparison_reads(&workbench).try_into().unwrap();
    let written = index_snapshot(&target.path, "written", "staged\n");
    let stage_base = git_worktree_snapshot(&state, &[&target.path], &[], &[&target.path]);
    let stage_after = git_worktree_snapshot(&state, &[&target.path], &[&target.path], &[]);
    assert!(
        workbench
            .pages
            .publish_git_worktree(stage_after.clone())
            .is_some()
    );
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id: pane.buffer_id,
                sequence: *sequence,
                version: *version,
                snapshot: written.clone(),
                git_worktree: Ok(git_stage_update(stage_after, Some(&stage_base))),
            },
            &state,
        )
        .unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &earlier,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: target.clone(),
            baseline: index_snapshot(&target.path, "late", "stale\n"),
        },
    );
    let [retried] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!((retried.0, &retried.3), (sidebar, target));
    assert!(retried.1 > earlier.1);

    command(&mut workbench, &state, "focus-right");
    wait_for_file_gutter(&mut workbench, &state, pane);
    command(&mut workbench, &state, "diff.apply-selection");
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id,
            version,
            sequence,
            request,
        },
    ] = requests.as_slice()
    else {
        panic!("expected a new stage request using the written Index baseline");
    };
    assert_eq!(
        (*buffer_id, &request.index),
        (pane.buffer_id, &written.index)
    );

    let replayed = git_worktree_snapshot(&state, &[&target.path], &[&target.path], &[]);
    let latest = git_worktree_snapshot(&state, &[&target.path], &[&target.path], &[]);
    assert!(workbench.pages.publish_git_worktree(latest).is_some());
    let obsolete = index_snapshot(&target.path, "obsolete", "older stage\n");
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id: *buffer_id,
                sequence: *sequence,
                version: *version,
                snapshot: obsolete,
                git_worktree: Ok(git_stage_update(replayed, None)),
            },
            &state,
        )
        .unwrap();

    wait_for_file_gutter(&mut workbench, &state, pane);
    command(&mut workbench, &state, "diff.apply-selection");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { request, .. }] if request.index == written.index
    ));
}

#[test]
fn unstaging_a_single_file_hunk_keeps_the_cursor_through_the_index_refresh() {
    let (mut workbench, state) =
        standalone_staged_comparison("new a\ncontext\nnew long b\nnew second\n");
    workbench.invalidate_git_sidebar_comparison(None);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        8,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: "a".repeat(40),
            target: read.3.clone(),
            baseline: "old a\ncontext\nold b\nold second\n".into(),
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
                        original: 2..4,
                        modified: 2..4,
                    },
                    rows: PatchRow(6)..=PatchRow(9),
                },
            ],
        },
    );
    project_frame_with_deletion(&mut workbench, &state, "old a");
    workbench
        .documents
        .edit(8, 1, |text| {
            text.goto_vertical_line(1, 3, 1);
            Ok(TextEffect::default())
        })
        .unwrap();
    let effects = command(&mut workbench, &state, "git.diff.unstage-hunk");
    let [Effect::Command(action @ CommandAction::ApplyPagePatch { request, .. })] =
        effects.as_slice()
    else {
        panic!("expected a patch request")
    };
    assert_eq!(request.rows, [PatchRow(6)..=PatchRow(9)]);
    let id = zess_protocol::RequestId(11);
    workbench.begin_git_command(id, action).unwrap();
    workbench.finish_git_command(id, Some(&zess_protocol::CommandOutcome::Applied));
    assert_eq!(workbench.documents.position(8, 1), Some((3, 1)));

    workbench.invalidate_git_sidebar_comparison(None);
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &refresh,
        9,
        "old a\ncontext\nold b\nold second\n",
        "new a\ncontext\nold b\nold second\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "old a");
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 9);
    assert_eq!(frame.cursor.unwrap().1, hit(&frame, "old second").1);
    assert_eq!(workbench.documents.position(9, 1), Some((3, 1)));
}

#[test]
fn refreshing_a_staged_comparison_restores_the_current_document_view() {
    let text = "first long line\nsecond long line\nthird long line\n";
    let (mut workbench, state) = standalone_staged_comparison(text);
    let pane = workbench.active_pane().unwrap();
    let position = zess_protocol::workspace_view::DocumentViewState {
        ranges: vec![zess_protocol::TextRange {
            anchor: 18,
            head: 27,
        }],
        primary: 0,
        mode: "select".into(),
        scroll: 1,
        horizontal_scroll: 4,
        wrapped_anchor: None,
    };
    workbench
        .documents
        .restore_view(pane.buffer_id, pane.view_id, &position)
        .unwrap();

    workbench.invalidate_git_sidebar_comparison(None);
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &refresh, 9, "before\n", text);

    let pane = workbench.active_pane().unwrap();
    assert_eq!(pane.buffer_id, 9);
    assert_eq!(
        workbench.documents.view_state(pane.buffer_id, pane.view_id),
        Some(position)
    );
}

#[test]
fn project_diff_stages_the_selected_document_version_before_later_edits() {
    let (mut workbench, state, stage_base) = open_unstaged_project(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 7, "baseline\n", "working\n");
    command(&mut workbench, &state, "git.sidebar.focus-editor");
    command(&mut workbench, &state, "insert");
    workbench.key("X", &state, 100).unwrap();
    command(&mut workbench, &state, "escape");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while workbench.git_cursor_hunk(&state).is_none() {
        assert!(std::time::Instant::now() < deadline);
        workbench.poll_git_comparison();
        std::thread::yield_now();
    }
    command(&mut workbench, &state, "diff.apply-selection");
    command(&mut workbench, &state, "insert");
    workbench.key("Y", &state, 100).unwrap();

    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Edit { buffer_id: 7, sequence: 1, changes, .. }] if changes[0].insert == "X"
    ));
    for sequence in [1, 2] {
        workbench
            .apply_document(
                DocumentEvent::Applied {
                    buffer_id: 7,
                    sequence,
                    version: 1 + sequence,
                    modified: true,
                },
                &state,
            )
            .unwrap();
        if sequence == 1 {
            assert!(matches!(
                workbench.documents.requests().as_slice(),
                [DocumentRequest::History {
                    buffer_id: 7,
                    sequence: 2,
                    ..
                }]
            ));
        }
    }
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id: 7,
            sequence: 3,
            version: 3,
            request,
        },
    ] = requests.as_slice()
    else {
        panic!("the stage request should follow the first edit and its history update");
    };
    assert_eq!(
        request.index,
        index_snapshot("note.txt", &"a".repeat(40), "").index
    );
    let expected = zess_git::compare_lines("baseline\n", "Xworking\n");
    assert_eq!(request.changes, expected);
    assert!(workbench.documents.requests().is_empty());
    assert!(workbench.documents.text(7).unwrap().text().contains('Y'));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let prediction = loop {
        if let Some(prediction) = workbench.documents.optimistic_index(7) {
            break prediction;
        }
        assert!(std::time::Instant::now() < deadline);
        workbench.poll_syntax();
        std::thread::yield_now();
    };
    assert_eq!(prediction.text.as_str(), "Xworking\n");

    let receipt = DocumentEvent::Staged {
        buffer_id: 7,
        sequence: 3,
        version: 4,
        snapshot: IndexSnapshot {
            index: request.index.clone(),
            text: "Xworking\n".into(),
            staged: None,
        },
        git_worktree: Ok(git_stage_update(
            git_worktree_snapshot(&state, &["note.txt"], &[], &[]),
            Some(&stage_base),
        )),
    };
    workbench.apply_document(receipt.clone(), &state).unwrap();
    assert!(
        workbench
            .apply_document(receipt, &state)
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Edit { buffer_id: 7, sequence: 4, base_version: 4, changes, .. }]
            if changes[0].insert == "Y"
    ));
    assert_eq!(workbench.documents.modified(7), Some(true));
}

#[test]
fn project_diff_can_copy_and_stage_a_deleted_files_index_text() {
    let state = SessionSnapshot {
        styles: diff_styles(),
        ..Default::default()
    };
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
        DiffSide::Unstaged,
        &["deleted.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let baseline = index_snapshot("deleted.txt", &"a".repeat(40), "first line\nsecond line");
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        8,
        GitComparison::UnstagedDeletion {
            target: read.3.clone(),
            baseline: baseline.clone(),
        },
    );
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 8,
                version: 1,
                modified: false,
                readonly: true,
                language: None,
                path: None,
                text: String::new(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    let frame = project_frame_with_deletion(&mut workbench, &state, "first line");
    assert!(hit(&frame, "first line").1 < hit(&frame, "second line").1);
    command(&mut workbench, &state, "focus-right");
    assert!(workbench.active_git_baseline().unwrap().0.readonly());

    workbench.key("j", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor().0, 1);
    for key in HunkMotion::First.keys() {
        workbench.key(key, &state, 100).unwrap();
    }
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor().0, 0);
    for key in ["j", "v", "l", "l", "space"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(
        workbench
            .key("y", &state, 100)
            .unwrap()
            .iter()
            .any(|effect| {
                matches!(effect, Effect::ClipboardWrite { text, .. } if text == "sec")
            })
    );
    for key in ["space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(matches!(
        workbench.key("a", &state, 100).unwrap().as_slice(),
        [Effect::Command(CommandAction::StageWorktreeDeletion {
            subscription_id,
            path,
            index,
            selection: zess_git::DeletionSelection::File,
        })] if *subscription_id == subscription && path == "deleted.txt" && *index == baseline.index
    ));
    assert_eq!(workbench.documents.text(8).unwrap().text(), "");
}

#[test]
fn the_git_sidebar_receives_the_discard_decision_for_the_selected_file() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let mut registry = crate::workbench::tests::confirmation_registry("Enter");
    registry.scoped_buffer_command(
        "git.sidebar.discard",
        "Discard file changes",
        zess_plugin::CommandScope::focused(&["git-sidebar-unstaged"]),
        "git-sidebar",
        "discard",
    );
    registry.binding(
        "git-sidebar-unstaged",
        "normal",
        &["space", "g", "r"],
        "git.sidebar.discard",
    );
    workbench.set_catalog(registry.binding_catalog());
    let sidebar = workbench
        .git
        .as_ref()
        .unwrap()
        .pages
        .subscription()
        .unwrap();
    let purpose = "Discard file changes (restore from index): \"alpha.txt\"";
    for (key, cancelled, token) in [("Esc", true, "client:1"), ("Enter", false, "client:2")] {
        for key in ["space", "g"] {
            workbench.key(key, &state, 100).unwrap();
        }
        let effects = workbench.key("r", &state, 100).unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Command(CommandAction::Invoke {
                target: CommandTarget::Page { subscription_id, .. }, name, ..
            }) if *subscription_id == sidebar && name == "git.sidebar.discard"
        )));
        let generation = sidebar_generation(&workbench);
        publish_git_update(
            &mut workbench,
            &state,
            sidebar,
            generation,
            ResourceUpdateKind::Page,
            vec![HostRequest::MiniBuffer {
                purpose: purpose.into(),
                text: String::new(),
                mode: zess_plugin::MiniBufferMode::Text,
                key_scope: None,
                confirmation: Some(token.into()),
            }],
            None,
        );
        for unbound in ["y", "n"] {
            assert!(workbench.key(unbound, &state, 100).unwrap().is_empty());
        }
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(
            frame.status,
            format!("{purpose}  [Enter] Confirm  [Esc] Cancel")
        );
        if key == "Enter" {
            workbench.focus_git_sidebar(false);
        }
        let effects = workbench.key(key, &state, 100).unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Command(CommandAction::PagePrompt {
                subscription_id, input, purpose: submitted, confirmation: Some(answer), text, cancelled: result,
            }) if *subscription_id == sidebar && submitted == purpose && answer == token
                && text.is_empty() && *result == cancelled
                && input.selection.primary.as_deref() == Some("file:alpha.txt")
        )));
        workbench.page_prompt_result(sidebar, purpose, &zess_protocol::CommandOutcome::Applied);
        assert!(!workbench.editor.prompt_active());
    }
}
