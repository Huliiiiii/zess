use super::*;
use zess_plugin::review::{IndexRepresentation, ReviewQuote, ReviewSource};

#[test]
fn review_quotes_of_index_snapshots_keep_the_original_line_ending_representation() {
    for (representation, code) in [
        (IndexRepresentation::Blob, "index\n"),
        (IndexRepresentation::Worktree, "index\r\n"),
    ] {
        let (mut workbench, state) = browser();
        let id = zess_plugin::SnapshotId::index(
            "/repo".into(),
            "note.txt".into(),
            "b".repeat(40),
            representation,
        );
        let snapshot = zess_plugin::FileSnapshot {
            id,
            text: code.into(),
        };
        publish(
            &mut workbench,
            &state,
            PreviewContent::Snapshot { snapshot },
            true,
        );
        assert_eq!(
            workbench.selected_lines(&state).unwrap(),
            ReviewQuote {
                source: ReviewSource::Index {
                    path: "note.txt".into(),
                    representation
                },
                start_line: 1,
                end_line: 1,
                code: code.into(),
            }
        );
    }
}

#[test]
fn review_quotes_from_raw_patches_use_index_blobs_on_either_side() {
    for (side, marker) in [(DiffSide::Staged, "after"), (DiffSide::Unstaged, "before")] {
        let (mut workbench, state) = browser();
        text_bindings(&mut workbench);
        let diff = GitDiff {
            source: DiffSource::Changes { side },
            files: vec![file("note.txt", "@@ -1 +1 @@\n-before\n+after\n")],
            commit_parent: None,
        };
        publish(
            &mut workbench,
            &state,
            PreviewContent::GitDiff { diff },
            true,
        );
        let frame = workbench.render(&state, 160, 16).unwrap();
        mouse(&mut workbench, &state, &frame, MouseKind::Press, marker);
        assert_eq!(
            workbench.selected_lines(&state).unwrap(),
            ReviewQuote {
                source: ReviewSource::Index {
                    path: "note.txt".into(),
                    representation: IndexRepresentation::Blob
                },
                start_line: 1,
                end_line: 1,
                code: format!("{marker}\n"),
            }
        );
    }
}

#[test]
fn review_quotes_retain_both_revisions_of_a_renamed_file_and_their_line_endings() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let mut renamed = file(
        "new.txt",
        "@@ -7 +12 @@\n-\tbefore\r\n+  after\n\\ No newline at end of file\n",
    );
    renamed.target.original_path = Some("old.txt".into());
    publish(
        &mut workbench,
        &state,
        PreviewContent::GitDiff {
            diff: GitDiff {
                source: DiffSource::Commit {
                    commit: "a".repeat(40),
                },
                files: vec![renamed],
                commit_parent: Some("b".repeat(40)),
            },
        },
        true,
    );
    let frame = workbench.render(&state, 160, 16).unwrap();
    for (marker, path, commit, line, code) in [
        ("before", "old.txt", "b", 7, "\tbefore\r\n"),
        ("after", "new.txt", "a", 12, "  after"),
    ] {
        for kind in [MouseKind::Press, MouseKind::Release] {
            mouse(&mut workbench, &state, &frame, kind, marker);
        }
        assert_eq!(
            workbench.selected_lines(&state).unwrap(),
            ReviewQuote {
                source: ReviewSource::Commit {
                    path: path.into(),
                    commit: commit.repeat(40)
                },
                start_line: line,
                end_line: line,
                code: code.into(),
            }
        );
    }
}

#[test]
fn review_quotes_use_the_live_document_before_edits_are_sent() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    let text = workbench.documents.text_mut(pane.buffer_id).unwrap();
    text.set_mode(pane.view_id, "insert").unwrap();
    text.paste_text(pane.view_id, "unsaved ").unwrap();
    assert_eq!(
        workbench.selected_lines(&state).unwrap(),
        ReviewQuote {
            source: ReviewSource::Document {
                path: "note.txt".into()
            },
            start_line: 1,
            end_line: 1,
            code: "unsaved worktree\n".into(),
        }
    );
}

fn history(file: FileDiff) -> PreviewContent {
    PreviewContent::GitDiff {
        diff: GitDiff {
            source: DiffSource::Commit {
                commit: "new".into(),
            },
            files: vec![file],
            commit_parent: Some("old".into()),
        },
    }
}

#[test]
fn history_centers_the_visible_hunk_and_keeps_its_position_when_scrolling_down_at_eof() {
    let (mut workbench, state) = browser();
    let raw = "@@ -1,7 +1,13 @@\n+first\n a\n b\n c\n d\n e\n f\n g\n+start\n+two\n+middle\n+four\n+end\n";
    publish(&mut workbench, &state, history(file("note.txt", raw)), true);
    let before = workbench.render(&state, 160, 16).unwrap();
    assert_eq!(hit(&before, "start").1, 9);

    assert!(workbench.pages.command("git.goto_next_hunk", 1));
    // The 13-row body starts below the preview header.
    let frame = workbench.render(&state, 160, 16).unwrap();
    assert_eq!(hit(&frame, "middle").1, 7);
    let frame = workbench.render(&state, 160, 16).unwrap();
    assert_eq!(hit(&frame, "middle").1, 7);
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "middle",
    );
    let frame = workbench.render(&state, 160, 16).unwrap();
    assert_eq!(hit(&frame, "middle").1, 7);
}

#[test]
fn history_centers_search_matches_on_submit_and_repeat_but_keeps_the_preview_in_place() {
    let (mut workbench, state) = browser();
    modal_diff_bindings(&mut workbench);
    let raw = "@@ -1,8 +1,11 @@\n+first\n a\n b\n c\n d\n e\n f\n g\n h\n+match one\n+match two\n";
    publish(&mut workbench, &state, history(file("note.txt", raw)), true);
    workbench.render(&state, 160, 16).unwrap();
    command(&mut workbench, &state, "diff.search-forward");
    workbench.paste("match", &state).unwrap();
    let preview = workbench.render(&state, 160, 16).unwrap();
    assert_eq!(hit(&preview, "match one").1, 10);

    workbench.key("Enter", &state, 160).unwrap();
    let frame = workbench.render(&state, 160, 16).unwrap();
    assert_eq!(hit(&frame, "match one").1, 7);
    command(&mut workbench, &state, "diff.search-next");
    let frame = workbench.render(&state, 160, 16).unwrap();
    assert_eq!(hit(&frame, "match two").1, 7);
}

fn source_event(workbench: &Workbench) -> ResourceEvent {
    workbench
        .pages
        .take_requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::Update {
                        event: event @ ResourceEvent::CommitSource { .. },
                        ..
                    },
            } => Some(event),
            _ => None,
        })
        .expect("opening a diff source should issue a resource event")
}

#[test]
fn history_keeps_each_file_and_revision_in_its_own_source_document() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let mut renamed = file(
        "new.py",
        "@@ -7 +12 @@\n-old_name\n+new_name\n@@ -21 +26 @@\n-old_tail\n+new_tail\n",
    );
    renamed.target.original_path = Some("old.rs".into());
    let diff = GitDiff {
        source: DiffSource::Commit {
            commit: "a".repeat(40),
        },
        files: vec![file("first.rs", "@@ -1 +1 @@\n-before\n+after\n"), renamed],
        commit_parent: Some("b".repeat(40)),
    };
    publish(
        &mut workbench,
        &state,
        PreviewContent::GitDiff { diff },
        true,
    );
    let frame = workbench.render(&state, 160, 18).unwrap();
    for (marker, language, content) in [
        ("after", "rust", "after"),
        ("old_tail", "rust", "old_name\nold_tail"),
        ("new_tail", "python", "new_name\nnew_tail"),
    ] {
        for kind in [MouseKind::Press, MouseKind::Release] {
            mouse(&mut workbench, &state, &frame, kind, marker);
        }
        let (buffer, _) = workbench.pages.preview_text().unwrap();
        assert!(buffer.readonly());
        assert_eq!(buffer.language_id(), Some(language));
        assert_eq!(buffer.text(), content);
    }
    assert_eq!(
        workbench.selected_lines(&state).unwrap(),
        ReviewQuote {
            source: ReviewSource::Commit {
                path: "new.py".into(),
                commit: "a".repeat(40)
            },
            start_line: 26,
            end_line: 26,
            code: "new_tail\n".into(),
        }
    );
    for key in ["g", "space"] {
        workbench.key(key, &state, frame.width).unwrap();
    }
    assert!(
        matches!(source_event(&workbench), ResourceEvent::CommitSource {
        commit, path, line: 25, fullscreen: true,
    } if commit == "a".repeat(40) && path == "new.py")
    );
}

#[test]
fn history_selection_crosses_file_headers_on_the_same_side_only() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let diff = GitDiff {
        source: DiffSource::Commit {
            commit: "a".repeat(40),
        },
        files: vec![
            file("first.rs", "@@ -1 +1 @@\n-before\n+after\n"),
            file("removed.rs", "@@ -1 +0,0 @@\n-obsolete\n"),
            file("last.py", "@@ -3 +7 @@\n-old_name\n+new_name\n"),
        ],
        commit_parent: Some("b".repeat(40)),
    };
    publish(
        &mut workbench,
        &state,
        PreviewContent::GitDiff { diff },
        true,
    );
    let frame = workbench.render(&state, 160, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "after");
    for key in ["v", "j"] {
        workbench.key(key, &state, frame.width).unwrap();
    }
    assert_eq!(
        workbench.pages.file_references().unwrap().0.as_deref(),
        Some("last.py")
    );
    assert!(workbench.selected_lines(&state).is_err());
    let copied = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(copied.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { text, .. } if text == "after\nn"
    )));

    for (kind, marker) in [
        (MouseKind::Press, "new_name"),
        (MouseKind::Drag, "after"),
        (MouseKind::Release, "after"),
    ] {
        mouse(&mut workbench, &state, &frame, kind, marker);
    }
    workbench.render(&state, 48, 18).unwrap();
    let copied = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(copied.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { text, .. } if text == "after\nn"
    )));
}

#[test]
fn flipping_a_history_selection_moves_the_cursor_and_preserves_the_yanked_text() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let diff = GitDiff {
        source: DiffSource::Commit {
            commit: "a".repeat(40),
        },
        files: vec![
            file("first.rs", "@@ -0,0 +1 @@\n+first line\n"),
            file("last.py", "@@ -0,0 +1 @@\n+last line\n"),
        ],
        commit_parent: Some("b".repeat(40)),
    };
    publish(
        &mut workbench,
        &state,
        PreviewContent::GitDiff { diff },
        true,
    );
    let frame = workbench.render(&state, 160, 18).unwrap();
    command(&mut workbench, &state, "select-all");
    for (path, column) in [("first.rs", 0), ("last.py", 8)] {
        command(&mut workbench, &state, "flip-selections");
        assert_eq!(
            workbench.pages.file_references().unwrap().0.as_deref(),
            Some(path)
        );
        let (buffer, view) = workbench.pages.preview_text().unwrap();
        assert_eq!(buffer.view(view).cursor(), (0, column));
        workbench.key("y", &state, frame.width).unwrap();
        let mut draft = workbench.documents.draft("");
        draft.execute_command(1, "paste-before").unwrap();
        assert_eq!(draft.text(), "first line\nlast line");
    }
}

#[test]
fn switching_columns_cannot_jump_from_a_deleted_file_to_an_added_file() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let files = vec![
        file(
            "a.txt",
            "diff --git a/a.txt b/a.txt\ndeleted file mode 100644\n--- a/a.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-a-only-line\n",
        ),
        file(
            "b.txt",
            "diff --git a/b.txt b/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1 @@\n+b-only-line\n",
        ),
    ];
    publish(&mut workbench, &state, git_diff(files), true);
    let frame = workbench.render(&state, 160, 16).unwrap();
    hit(&frame, "a.txt");
    hit(&frame, "b.txt");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "a-only-line",
    );
    command(&mut workbench, &state, "focus-right");
    let frame = workbench.render(&state, 160, 16).unwrap();
    assert_eq!(selected(&frame), ["a-only-line"]);
    assert_eq!(
        workbench.pages.file_references().unwrap().0.as_deref(),
        Some("a.txt")
    );
}

#[test]
fn changing_layout_keeps_an_opposite_side_deletion_out_of_the_selection() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "--- a/note.txt\n+++ b/note.txt\n",
        "@@ -1,3 +1,4 @@\n",
        "+new top\n common\n-old only\n retained\n+new bottom\n",
    );
    let note = file("note.txt", raw);
    publish(&mut workbench, &state, git_diff(vec![note.clone()]), true);
    let frame = workbench.render(&state, 160, 16).unwrap();
    for (kind, marker) in [
        (MouseKind::Press, "new top"),
        (MouseKind::Drag, "new bottom"),
    ] {
        mouse(&mut workbench, &state, &frame, kind, marker);
    }
    let frame = workbench.render(&state, 48, 16).unwrap();
    for kind in [MouseKind::Drag, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "new b");
    }
    let other = file("before.txt", "@@ -0,0 +1 @@\n+unrelated\n");
    publish(&mut workbench, &state, git_diff(vec![other, note]), false);
    workbench.render(&state, 160, 16).unwrap();
    let copied = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(copied.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { text, .. } if text == "new top\ncommon\nretained\nn"
    )));
}

#[test]
fn refreshing_a_drag_on_the_right_excludes_a_new_deletion_on_the_left() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let preview = |hunk: &str| {
        let raw =
            format!("diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n{hunk}");
        git_diff(vec![file("note.txt", &raw)])
    };
    publish(
        &mut workbench,
        &state,
        preview("@@ -1,2 +1,3 @@\n ctx\n+new\n old\n"),
        true,
    );
    let frame = workbench.render(&state, 160, 16).unwrap();
    let (column, _) = hit(&frame, "new");
    for (kind, marker) in [
        (MouseKind::Press, "ctx"),
        (MouseKind::Drag, "new"),
        (MouseKind::Release, "new"),
    ] {
        let (_, row) = hit(&frame, marker);
        workbench
            .mouse(
                &MouseEvent { kind, column, row },
                &state,
                frame.width,
                frame.height,
            )
            .unwrap();
    }
    workbench.render(&state, 150, 16).unwrap();
    publish(
        &mut workbench,
        &state,
        preview("@@ -1,2 +1,2 @@\n ctx\n-old\n+new\n"),
        false,
    );
    let frame = workbench.render(&state, 150, 16).unwrap();
    hit(&frame, "old");
    let copied = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(copied.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { text, .. } if text == "ctx\nn"
    )));
}

#[test]
fn refreshing_another_file_keeps_the_hunk_cursor_on_the_clicked_addition() {
    let (mut workbench, state) = browser();
    let note = file("note.txt", "@@ -1 +1 @@\n-before\n+after\n");
    publish(&mut workbench, &state, git_diff(vec![note.clone()]), true);
    let frame = workbench.render(&state, 160, 16).unwrap();
    for kind in [MouseKind::Press, MouseKind::Release] {
        mouse(&mut workbench, &state, &frame, kind, "after");
    }
    workbench.render(&state, 150, 16).unwrap();
    let other = file("other.txt", "@@ -0,0 +1 @@\n+unrelated\n");
    publish(&mut workbench, &state, git_diff(vec![other, note]), false);
    command(&mut workbench, &state, "diff.toggle-selection");
    let frame = workbench.render(&state, 150, 16).unwrap();
    assert_eq!(selected(&frame), ["after"]);
}

#[test]
fn historical_rename_uses_the_old_path_in_its_parent_after_return_and_focus() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let raw = concat!(
        "diff --git a/old/note.txt b/new/note.txt\n",
        "similarity index 80%\n",
        "rename from old/note.txt\n",
        "rename to new/note.txt\n",
        "--- a/old/note.txt\n",
        "+++ b/new/note.txt\n",
        "@@ -1,3 +1,3 @@\n",
        " shared line\n",
        "-before\n",
        "+after\n",
        " tail line\n",
    );
    let mut renamed = file("new/note.txt", raw);
    renamed.target.original_path = Some("old/note.txt".into());
    publish(&mut workbench, &state, history(renamed), true);
    let frame = workbench.render(&state, 160, 18).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "shared line",
    );
    command(&mut workbench, &state, "preview.return");
    workbench.render(&state, 48, 18).unwrap();
    command(&mut workbench, &state, "preview.focus");
    workbench.render(&state, 48, 18).unwrap();
    assert_eq!(
        workbench.pages.file_references().unwrap().0.as_deref(),
        Some("old/note.txt")
    );
    for key in ["g", "space"] {
        workbench.key(key, &state, 48).unwrap();
    }

    assert!(matches!(
        source_event(&workbench),
        ResourceEvent::CommitSource {
            commit,
            path,
            line: 0,
            fullscreen: true,
        } if commit == "old" && path == "old/note.txt"
    ));
}

#[test]
fn history_opens_the_clicked_revision_when_unmatched_lines_share_a_row() {
    let patch = concat!(
        "@@ -1,6 +1,5 @@\n",
        "-aaaa\n-bbbb\n-first(old)\n-second(old)\n-cccc\n",
        "+xxxx\n+first(new)\n+second(new)\n+yyyy\n same\n",
    );
    for (target, revision, line) in [("bbbb", "old", 1), ("xxxx", "new", 0)] {
        let (mut workbench, state) = browser();
        text_bindings(&mut workbench);
        publish(
            &mut workbench,
            &state,
            history(file("note.txt", patch)),
            true,
        );
        let frame = workbench.render(&state, 160, 16).unwrap();
        let (_, first) = hit(&frame, "aaaa");
        for (y, (old, new)) in (first + 1..).zip([
            ("bbbb", "xxxx"),
            ("first(old)", "first(new)"),
            ("second(old)", "second(new)"),
            ("cccc", "yyyy"),
        ]) {
            assert_eq!(hit(&frame, old).1, y);
            assert_eq!(hit(&frame, new).1, y);
        }
        mouse(&mut workbench, &state, &frame, MouseKind::Press, target);
        for key in ["g", "space"] {
            workbench.key(key, &state, frame.width).unwrap();
        }
        assert!(matches!(
            source_event(&workbench),
            ResourceEvent::CommitSource {commit, line: actual, ..}
                if commit == revision && actual == line
        ));
    }
}

#[test]
fn an_empty_last_line_aligns_with_its_replacement_on_either_side() {
    for raw in ["@@ -1 +1 @@\n-\n+x\n", "@@ -1 +1 @@\n-x\n+\n"] {
        let (mut workbench, state) = browser();
        publish(
            &mut workbench,
            &state,
            history(file("empty.txt", raw)),
            true,
        );
        let frame = workbench.render(&state, 160, 10).unwrap();
        let (_, row) = hit(&frame, "▕│▏");
        let numbers = frame.rows[usize::from(row)]
            .spans
            .iter()
            .filter(|span| span.text.trim() == "1")
            .count();
        assert_eq!(numbers, 2);
    }
}

#[test]
fn end_of_file_opens_the_last_historical_line_even_with_a_final_newline() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let patch = file("note.txt", "@@ -1 +1 @@\n-before\n+after\n");
    publish(&mut workbench, &state, history(patch), true);
    workbench.render(&state, 120, 12).unwrap();
    command(&mut workbench, &state, "focus-right");
    for key in ["g", "e", "g", "space"] {
        workbench.key(key, &state, 120).unwrap();
    }
    assert!(matches!(
        source_event(&workbench),
        ResourceEvent::CommitSource {commit, path, line: 0, fullscreen: true}
            if commit == "new" && path == "note.txt"
    ));
}

#[test]
fn clicking_the_left_columns_edge_keeps_the_cursor_on_that_line() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let raw = "@@ -1,2 +1,2 @@\n-abcdefghij\n+x\n context\n";
    publish(&mut workbench, &state, history(file("note.txt", raw)), true);
    let frame = workbench.render(&state, 160, 14).unwrap();
    let (column, second_row) = hit(&frame, "context");
    let text = frame.rows[usize::from(second_row)]
        .spans
        .iter()
        .map(|s| s.text.as_str())
        .collect::<String>();
    let divider = text
        .chars()
        .enumerate()
        .find(|&(x, c)| c == '│' && x > usize::from(column))
        .unwrap()
        .0;
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::Press,
                column: u16::try_from(divider - 1).unwrap(),
                row: second_row,
            },
            &state,
            frame.width,
            frame.height,
        )
        .unwrap();
    let frame = workbench.render(&state, 160, 14).unwrap();
    assert_eq!(frame.cursor.unwrap().1, second_row);
}
