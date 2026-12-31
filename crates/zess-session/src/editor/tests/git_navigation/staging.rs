use super::*;
use std::cell::Cell;
use zess_plugin::ItemSourceRevision;
use zess_protocol::{
    CommandAction, CommandOutcome, CommandTarget,
    resource::{PageCommandInput, PageId, PageInput, PageSource, ResourceEvent, ResourceRequest},
};

pub(super) fn open_git_page(
    session: &mut Session,
    subscription_id: u64,
) -> (PageInput, ItemSourceRevision) {
    let input = PageInput {
        generation: 1,
        mode: "normal".into(),
        selection: ItemSelection::default(),
        register: None,
        filter: None,
        source_buffer: None,
        width: 40,
        active: true,
        preview_width: 39,
        preview_height: 15,
    };
    session.handle_resource(ResourceRequest::Subscribe {
        subscription_id,
        page_id: PageId {
            context_epoch: 0,
            sequence: subscription_id,
        },
        clone_from: None,
        source: PageSource {
            kind: "git-sidebar".into(),
            argument: json!({}),
        },
        input: input.clone(),
    });
    let revision = Cell::new(None);
    wait_until(session, |session| {
        let received = session
            .take_resource_updates()
            .into_iter()
            .find_map(|update| {
                let display = update.output.display?;
                if display.loading || !display.rows.iter().any(|row| row.id == "file:note.txt") {
                    return None;
                }
                update.output.item_source_revision
            });
        revision.set(received);
        received.is_some()
    });
    (input, revision.into_inner().unwrap())
}

#[test]
fn opening_an_index_comparison_source_resolves_its_line_in_the_worktree() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "preface\nfirst\nsecond\n");
    let mut session = fixture.session(std::slice::from_ref(&path));
    let target = session.snapshot().views[0].buffer_id;
    let source_buffer_id = session.add_snapshot_buffer(zess_plugin::FileSnapshot {
        id: zess_plugin::SnapshotId {
            repository: fixture.0.to_string_lossy().into_owned(),
            commit: "index".into(),
            path: "note.txt".into(),
            blob: "staged".into(),
        },
        text: "first\nsecond\n".into(),
    });
    let action = CommandAction::OpenComparisonSource {
        source_buffer_id,
        path: "note.txt".into(),
        line: 1,
    };

    assert_eq!(
        session.begin_operation("open-index-source", &action),
        Some(CommandOutcome::DocumentLocationOpened {
            buffer_id: target,
            position: Some("preface\nfirst\n".len()),
            version: session.document(target).unwrap().document_version(),
        })
    );

    fs::remove_file(&path).unwrap();
    let before = session.snapshot().buffers;
    assert_eq!(
        session.begin_operation("open-deleted-source", &action),
        Some(CommandOutcome::Failed {
            error: zess_error::ErrorReport::message("Git source file no longer exists"),
        })
    );
    assert_eq!(session.snapshot().buffers, before);
}

#[test]
fn staging_the_selected_file_finishes_after_its_page_detaches() {
    let (fixture, _) = repository();
    fixture.write("another.txt", "untracked");
    let mut session = fixture.session(&[]);
    let subscription_id = 7;
    let (mut input, revision) = open_git_page(&mut session, subscription_id);
    input.selection = ItemSelection {
        primary: Some("file:note.txt".into()),
        anchor: Some("file:note.txt".into()),
        selected: vec!["file:note.txt".into()],
    };
    let command_input = PageCommandInput {
        generation: input.generation + 1,
        selection: input.selection.clone(),
        item_source_revision: Some(revision),
        register: None,
    };
    input.generation += 1;
    session.handle_resource(ResourceRequest::Update {
        subscription_id,
        input,
        event: ResourceEvent::Select {
            navigation: ItemNavigation::Step,
        },
    });
    assert_eq!(
        session.begin_operation(
            "stage",
            &CommandAction::Invoke {
                document: None,
                target: CommandTarget::Page {
                    subscription_id,
                    input: command_input,
                },
                name: "git.sidebar.stage".into(),
                argument: json!({})
            }
        ),
        None
    );
    assert!(
        session.take_resource_updates().into_iter().any(|update| {
            update.output.display.is_some_and(|display| {
                display.loading && display.status["git"]["write_epoch"].is_u64()
            })
        }),
        "invoking Git stage should immediately publish the pending write"
    );
    session.detach_resources(None, |_| false);
    let completion = Cell::new(None);
    wait_until(&mut session, |session| {
        let outcome = session
            .take_operation_completions()
            .into_iter()
            .find_map(|(id, outcome)| (id == "stage").then_some(outcome));
        let found = outcome.is_some();
        completion.set(outcome);
        found
    });
    assert!(matches!(
        completion.into_inner(),
        Some(CommandOutcome::GitUpdated { .. })
    ));
    assert_eq!(
        git(&fixture, &["diff", "--cached", "--name-only"]),
        "note.txt"
    );
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "working");
}

#[test]
fn staging_requires_the_invoked_selection_to_match_the_current_git_status() {
    let (fixture, path) = repository();
    fixture.write("other.txt", "untracked");
    fixture.write("surviving.txt", "untracked");
    let mut session = fixture.session(&[]);
    let subscription_id = 7;
    let (mut input, revision) = open_git_page(&mut session, subscription_id);
    let selection = ItemSelection {
        primary: Some("file:note.txt".into()),
        anchor: Some("file:note.txt".into()),
        selected: vec!["file:note.txt".into(), "file:surviving.txt".into()],
    };
    let generation = input.generation + 1;
    let stage_action = |selection, revision| CommandAction::Invoke {
        document: None,
        target: CommandTarget::Page {
            subscription_id,
            input: PageCommandInput {
                generation,
                selection,
                item_source_revision: Some(revision),
                register: None,
            },
        },
        name: "git.sidebar.stage".into(),
        argument: json!({}),
    };
    let stale = stage_action(selection.clone(), revision);
    input.selection = selection;
    input.generation = generation;
    session.handle_resource(ResourceRequest::Update {
        subscription_id,
        input: input.clone(),
        event: ResourceEvent::Select {
            navigation: ItemNavigation::Step,
        },
    });
    fs::write(path, "historical\n").unwrap();
    session.services.borrow_mut().invalidate_fs();
    let current_revision = Cell::new(None);
    wait_until(&mut session, |session| {
        let received = session
            .take_resource_updates()
            .into_iter()
            .find_map(|update| {
                let selection = update.output.selection?;
                let display = update.output.display?;
                if selection.primary.as_deref() != Some("file:other.txt")
                    || display.loading
                    || display.rows.iter().any(|row| row.id == "file:note.txt")
                {
                    return None;
                }
                update.output.item_source_revision
            });
        current_revision.set(received);
        received.is_some()
    });
    let outcome = session.begin_operation("stage-stale", &stale);
    assert!(
        matches!(outcome, Some(CommandOutcome::Failed { error: zess_error::ErrorReport { ref message, .. } })
            if message == "Git status changed; select the files again"),
        "{outcome:?}"
    );
    assert_eq!(git(&fixture, &["diff", "--cached", "--name-only"]), "");

    input.selection = ItemSelection {
        primary: Some("file:surviving.txt".into()),
        anchor: Some("file:surviving.txt".into()),
        selected: vec!["file:surviving.txt".into()],
    };
    let surviving = stage_action(
        input.selection.clone(),
        current_revision.into_inner().unwrap(),
    );
    input.generation += 1;
    input.register = Some('a');
    session.take_resource_updates();
    session.handle_resource(ResourceRequest::Update {
        subscription_id,
        input,
        event: ResourceEvent::Register,
    });
    assert_eq!(session.begin_operation("stage-surviving", &surviving), None);
    assert!(session.take_resource_updates().into_iter().any(|update| {
        update
            .output
            .selection
            .is_some_and(|selection| selection.primary.as_deref() == Some("file:other.txt"))
    }));
    wait_until(&mut session, |session| {
        session
            .take_operation_completions()
            .iter()
            .any(|(id, outcome)| {
                id == "stage-surviving" && matches!(outcome, CommandOutcome::GitUpdated { .. })
            })
    });
    assert_eq!(
        git(&fixture, &["diff", "--cached", "--name-only"]),
        "surviving.txt"
    );
}

fn selected_diff_row(session: &mut Session, content: &str) {
    let view = session.client_state.focus;
    let buffer = session.client_state.views[&view].location.buffer;
    let Buffer::PreviewDiff { diff, .. } = &session.buffers[&buffer] else {
        panic!("expected diff")
    };
    let row = diff.raw.lines().position(|line| line == content).unwrap();
    let selection = &mut session
        .client_state
        .views
        .get_mut(&view)
        .unwrap()
        .location
        .diff_selection;
    *selection = diff::Selection::Line { head: None };
    assert!(selection.select_at(&diff.index, row, false));
}

#[test]
fn hunk_navigation_selects_change_blocks_and_line_mode_moves_between_rows() {
    let (fixture, path) = repository();
    let mut baseline = String::new();
    for n in 0..25 {
        writeln!(baseline, "line {n}").unwrap();
    }
    fs::write(&path, &baseline).unwrap();
    git(&fixture, &["add", "note.txt"]);
    git(&fixture, &["commit", "--quiet", "-m", "many lines"]);
    fs::write(
        &path,
        baseline
            .replace("line 1\n", "first\n")
            .replace("line 22\n", "second\n"),
    )
    .unwrap();
    git(&fixture, &["commit", "--quiet", "-am", "additions"]);
    let mut session = fixture.session(&[]);
    open_commit_files(&mut session);
    session.input("Enter");
    settle(&mut session);
    let target = session.client_state.focus;
    let buffer = session.client_state.views[&target].location.buffer;
    let Buffer::PreviewDiff { diff, .. } = &session.buffers[&buffer] else {
        panic!("expected diff")
    };
    let blocks = diff.index.blocks.clone();
    assert_eq!(blocks.len(), 2);
    assert!(matches!(
        session.client_state.views[&target].location.diff_selection,
        diff::Selection::Block { .. }
    ));
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .rows(&diff.index)
            .unwrap(),
        blocks[0]
    );
    session.input("j");
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row()
            .unwrap(),
        *blocks[1].start()
    );
    session.input("{");
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row()
            .unwrap(),
        *blocks[0].start()
    );
    session
        .execute_command("diff.toggle-selection", &json!({}))
        .unwrap();
    assert!(matches!(
        session.client_state.views[&target].location.diff_selection,
        diff::Selection::Line { .. }
    ));
    session.input("l");
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row()
            .unwrap(),
        *blocks[0].start() + 1
    );
    session
        .execute_command("diff.range-selection", &json!({}))
        .unwrap();
    session.input("j");
    session.input("Esc");
    assert_eq!(session.client_state.focus, target);
    assert!(matches!(
        session.client_state.views[&target].location.diff_selection,
        diff::Selection::Line { .. }
    ));
    session.input("Esc");
    assert_eq!(session.client_state.focus, target);
    input_command(&mut session, "q");
    assert_ne!(session.client_state.focus, target);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The search sequence checks preview and cancellation on one diff, then uses the shared pattern in a text document and back in the diff."
)]
fn diff_search_previews_and_cancels_rows_and_shares_the_text_search_pattern() {
    let (fixture, path) = repository();
    fs::write(&path, "historical\nfirst addition\nsecond addition\n").unwrap();
    git(&fixture, &["commit", "--quiet", "-am", "additions"]);
    let mut session = fixture.session(std::slice::from_ref(&path));
    open_commit_files(&mut session);
    session.input("Enter");
    let target = session.client_state.focus;
    let buffer = session.client_state.views[&target].location.buffer;
    selected_diff_row(&mut session, "+first addition");
    let initial = session.client_state.views[&target]
        .location
        .diff_selection
        .row()
        .unwrap();
    for key in ["/", "a", "d", "d", "i", "t", "i", "o", "n"] {
        session.input(key);
    }
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row()
            .unwrap(),
        initial + 1
    );
    session.input("Enter");
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row()
            .unwrap(),
        initial + 1
    );
    assert_eq!(
        session.client_state.registers.search_pattern().as_deref(),
        Some("addition")
    );
    session.input("n");
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row()
            .unwrap(),
        initial
    );
    session.input("N");
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row()
            .unwrap(),
        initial + 1
    );
    session.snapshot();
    let scroll = session.client_state.views[&target].location.scroll;
    for key in ["?", "h", "i", "s", "t"] {
        session.input(key);
    }
    assert!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row()
            .unwrap()
            < initial
    );
    session.input("Esc");
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row()
            .unwrap(),
        initial + 1
    );
    assert_eq!(session.client_state.views[&target].location.scroll, scroll);
    assert_eq!(
        session.client_state.registers.search_pattern().as_deref(),
        Some("addition")
    );
    assert_eq!(session.client_state.views[&target].location.buffer, buffer);
    for key in ["g", "space"] {
        session.input(key);
    }
    settle(&mut session);
    let editor = session.client_state.focus;
    let text = session
        .buffers
        .get_mut(&session.client_state.views[&editor].location.buffer)
        .unwrap()
        .text()
        .unwrap();
    text.goto_line(editor, 0);
    session.input("n");
    let text = session
        .buffers
        .get_mut(&session.client_state.views[&editor].location.buffer)
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(text.view(editor).cursor().0, 1);
    for key in ["/", "h", "i", "s", "t", "Enter"] {
        session.input(key);
    }
    open_commit_files(&mut session);
    session.input("Enter");
    session.input("n");
    let view = &session.client_state.views[&session.client_state.focus];
    let Buffer::PreviewDiff { diff, .. } = &session.buffers[&view.location.buffer] else {
        panic!("expected diff")
    };
    assert_eq!(
        diff.line(view.location.diff_selection.row().unwrap()),
        " historical"
    );
}

#[test]
fn a_diff_without_text_lines_has_no_selection_or_source_jump() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("f"), "source text\n").unwrap();
    let mut session = fixture.session(&[]);
    let source = session.client_state.focus;
    session
        .show_preview(
            session.client_state.views.page_id(source),
            "f".into(),
            PreviewContent::Diff {
                text: "diff --git a/f b/f\nBinary files a/f and b/f differ\n".into(),
            },
            true,
        )
        .unwrap();
    let target = session.client_state.focus;
    session
        .execute_command("diff.range-selection", &json!({}))
        .unwrap();
    for key in ["j", "k", "g", "g", "g", "e"] {
        session.input(key);
    }
    let snapshot = session.selection_snapshot();
    assert_eq!(snapshot["diff_selection"]["row"], Value::Null);
    assert_eq!(snapshot["diff_selection"]["start_row"], Value::Null);
    assert_eq!(snapshot["diff_selection"]["end_row"], Value::Null);
    let error = session
        .execute_command("diff.edit-source", &json!({}))
        .unwrap_err();
    assert_eq!(error.to_string(), "this diff has no selected source line");
    assert_eq!(session.client_state.focus, target);
    let view = view_snapshot(&mut session, target);
    assert_eq!(
        item_rows(&view.content)[1].text,
        "Binary files a/f and b/f differ"
    );
    assert_eq!(
        view.selection,
        zess_protocol::ViewSelection::Items {
            ids: vec![],
            primary: None
        }
    );
}

#[test]
fn diff_boundary_navigation_preserves_ranges_and_skips_metadata() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let source = session.client_state.focus;
    session
        .show_preview(
            session.client_state.views.page_id(source),
            "f".into(),
            PreviewContent::Diff {
                text: "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n context\n-old\n+new\n@@ -10 +10 @@\n-last\n+end\n\\ No newline at end of file\n".into(),
            },
            true,
        )
        .unwrap();
    let target = session.client_state.focus;
    session
        .execute_command("diff.toggle-selection", &json!({}))
        .unwrap();
    for key in ["g", "g"] {
        session.input(key);
    }
    assert_eq!(
        session.client_state.views[&target]
            .location
            .diff_selection
            .row(),
        Some(4)
    );
    session
        .execute_command("diff.range-selection", &json!({}))
        .unwrap();
    for key in ["g", "e"] {
        session.input(key);
    }
    let buffer = session.client_state.views[&target].location.buffer;
    let Buffer::PreviewDiff { diff, .. } = &session.buffers[&buffer] else {
        panic!("expected diff")
    };
    let selection = &session.client_state.views[&target].location.diff_selection;
    assert_eq!(selection.row(), Some(9));
    assert_eq!(selection.rows(&diff.index).unwrap(), 4..=9);
    assert!(matches!(selection, diff::Selection::Range { .. }));
    assert!(!selection.contains(&diff.index, 7));
    for key in ["2", "g", "g"] {
        session.input(key);
    }
    let view = &session.client_state.views[&target];
    assert_eq!(view.location.diff_selection.row(), Some(5));
    assert!(matches!(
        view.location.diff_selection,
        diff::Selection::Range { .. }
    ));
    assert!(view.count.is_empty());
    session
        .execute_command("diff.toggle-selection", &json!({}))
        .unwrap();
    for key in ["g", "e"] {
        session.input(key);
    }
    let selection = &session.client_state.views[&target].location.diff_selection;
    assert_eq!(selection.row(), Some(8));
    assert!(matches!(selection, diff::Selection::Block { .. }));
}

#[test]
fn diff_half_page_navigation_uses_the_viewport_and_preserves_line_mode() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.resize(80, 12);
    let source = session.client_state.focus;
    let mut lines = String::new();
    for line in 0..40 {
        writeln!(lines, "+line {line}").unwrap();
    }
    session
        .show_preview(
            session.client_state.views.page_id(source),
            "f".into(),
            PreviewContent::Diff {
                text: format!("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -0,0 +1,40 @@\n{lines}"),
            },
            true,
        )
        .unwrap();
    let target = session.client_state.focus;
    session
        .execute_command("diff.toggle-selection", &json!({}))
        .unwrap();
    session.snapshot();
    let half_page = (session.client_state.views[&target].viewport_height / 2).max(1);
    session.input("C-d");
    let view = &session.client_state.views[&target];
    assert_eq!(view.location.diff_selection.row(), Some(4 + half_page));
    assert!(view.location.scroll > 0);
    assert!(matches!(
        view.location.diff_selection,
        diff::Selection::Line { .. }
    ));
    for key in ["2", "C-d"] {
        session.input(key);
    }
    let view = &session.client_state.views[&target];
    assert_eq!(view.location.diff_selection.row(), Some(4 + 3 * half_page));
    assert!(view.count.is_empty());
    for key in ["3", "C-u"] {
        session.input(key);
    }
    let view = &session.client_state.views[&target];
    assert_eq!(view.location.diff_selection.row(), Some(4));
    assert!(matches!(
        view.location.diff_selection,
        diff::Selection::Line { .. }
    ));
    assert!(view.count.is_empty());
}
