use super::*;
use crate::workbench::tests::fixtures::{Terminal, cell};
use zess_protocol::{
    DocumentRanges, ProjectDocumentEdit, ProjectHistoryDirection, ProjectTransaction,
    ProjectTransactionId, TextRange,
    document::{
        DocumentChange, DocumentHistory, DocumentRequest, DocumentSelection, HistoryRevision,
    },
    workspace_view::ReferencePages,
};

fn transaction(buffers: &[u64]) -> ProjectTransaction {
    ProjectTransaction {
        id: ProjectTransactionId(42),
        title: "Rename variable".into(),
        documents: buffers
            .iter()
            .map(|&buffer_id| ProjectDocumentEdit {
                buffer_id,
                version: 1,
                modified_before_edit: false,
                ranges: std::iter::once(2..4).collect(),
            })
            .collect(),
    }
}

fn terminal() -> Terminal {
    let mut terminal = Terminal::document("source");
    let state = &mut terminal.state;
    state.editor_options.mouse = true;
    let mut second = state.buffers[0].clone();
    second.id = 8;
    second.kind = BufferKind::Text {
        path: Some("/project/other.rs".into()),
    };
    second.modified = true;
    state.buffers.push(second);
    state.workspace.buffers.push(8);
    terminal.bindings(&[
        ("global", "normal", &["C-o"], "jump-backward"),
        ("project-results", "normal", &["}"], "project-results.next"),
        (
            "project-results",
            "normal",
            &["g", "f"],
            "project-results.open-source",
        ),
        ("project-edits", "normal", &["}"], "project-edits.next"),
        ("project-edits", "normal", &["{"], "project-edits.previous"),
        (
            "project-edits",
            "normal",
            &["g", "f"],
            "project-edits.open-source",
        ),
        ("text", "normal", &["j"], "move-down"),
        ("text", "normal", &["g", "g"], "goto-file-start"),
        ("text", "normal", &["g", "e"], "goto-file-end"),
        ("text", "normal", &["d"], "delete"),
        ("text", "normal", &["i"], "insert"),
        ("text", "insert", &["Esc"], "escape"),
        ("text", "normal", &["u"], "undo"),
        ("text", "normal", &["U"], "redo"),
    ]);
    terminal
}

fn load_other(terminal: &mut Terminal) {
    let DocumentEvent::Snapshot(mut other) = snapshot(8) else {
        unreachable!()
    };
    other.modified = true;
    terminal
        .workbench
        .apply_document(DocumentEvent::Snapshot(other), &terminal.state)
        .unwrap();
}

fn active(terminal: &Terminal) -> DocumentPane {
    terminal.workbench.active_document(&terminal.state).unwrap()
}

#[test]
fn opening_a_source_and_jumping_back_restores_the_excerpt_and_its_viewport() {
    let mut terminal = terminal();
    terminal.height = 5;
    terminal
        .workbench
        .open_project_edits(transaction(&[7, 8]), &terminal.state, true);
    load_other(&mut terminal);
    let first = active(&terminal);
    assert_ne!(first.view_id, terminal.active_view());
    terminal.key("}");
    let second = active(&terminal);
    assert_eq!(second.buffer_id, 8);
    assert_eq!(
        terminal.workbench.documents.position(8, second.view_id),
        Some((0, 2))
    );
    terminal.key("{");
    assert_eq!(active(&terminal), first);
    terminal.key("j");
    assert_eq!(active(&terminal), second);
    let point = cell(&terminal.render(), "fghi");
    terminal.mouse(MouseKind::Press, point);
    terminal.mouse(MouseKind::Release, point);
    terminal.key("g");
    terminal.key("f");
    assert_eq!(
        active(&terminal),
        DocumentPane {
            view_id: 1,
            buffer_id: 8
        }
    );
    assert_eq!(terminal.workbench.documents.position(8, 1), Some((0, 5)));
    terminal.key("C-o");
    assert_eq!(active(&terminal), second);
    assert_eq!(
        terminal.workbench.documents.position(8, second.view_id),
        Some((0, 5))
    );
    assert_eq!(cell(&terminal.render(), "fghi"), point);
}

#[test]
fn split_results_share_edits_but_keep_their_own_active_file() {
    let mut terminal = terminal();
    terminal
        .workbench
        .open_project_edits(transaction(&[7, 8]), &terminal.state, true);
    load_other(&mut terminal);
    let first = active(&terminal);
    terminal.native("vsplit");
    let second = active(&terminal);
    assert_ne!(first.view_id, second.view_id);
    for key in ["i", "!", "Esc", "}"] {
        terminal.key(key);
    }
    // Inserting before the first change moved its start past the inserted character.
    assert_eq!(active(&terminal), second);
    assert_eq!(
        terminal.workbench.documents.position(7, second.view_id),
        Some((0, 3))
    );
    terminal.key("}");
    assert_eq!(active(&terminal).buffer_id, 8);
    terminal.native("focus-next");
    assert_eq!(active(&terminal), first);
    assert_eq!(
        terminal.workbench.documents.text(7).unwrap().text(),
        "so!urce"
    );
    let frame = terminal.render();
    assert_eq!(
        fixtures::row_text(&frame.rows[1])
            .matches("so!urce")
            .count(),
        2
    );
}

#[test]
fn saving_and_closing_waits_for_all_changed_files_and_retains_the_layer_on_failure() {
    let mut terminal = terminal();
    let w = &mut terminal.workbench;
    w.open_project_edits(transaction(&[7, 8]), &terminal.state, true);
    let id = w.stack_top(1);
    assert!(
        w.native("quit", Value::Null, &terminal.state, &mut Vec::new())
            .is_err()
    );
    w.documents.requests();
    let DocumentEvent::Snapshot(mut source) = snapshot(7) else {
        unreachable!()
    };
    source.modified = true;
    source.text = "source".into();
    w.apply_document(DocumentEvent::Snapshot(source), &terminal.state)
        .unwrap();
    load_other(&mut terminal);
    let w = &mut terminal.workbench;
    native(w, &terminal.state, "write-quit");
    assert_eq!(
        w.documents.requests(),
        [7, 8].map(|buffer_id| DocumentRequest::Save {
            buffer_id,
            version: 1,
            sequence: 1,
            path: None
        })
    );
    w.apply_document(
        DocumentEvent::Saved {
            buffer_id: 7,
            sequence: 1,
            version: 1,
        },
        &terminal.state,
    )
    .unwrap();
    assert_eq!(w.stack_top(1), id);
    w.apply_document(
        DocumentEvent::Failed {
            buffer_id: 8,
            sequence: 1,
            error: zess_error::ErrorReport {
                message: "failed".into(),
                source: None,
            },
        },
        &terminal.state,
    )
    .unwrap();
    assert_eq!(w.stack_top(1), id);
    native(w, &terminal.state, "write-quit");
    assert_eq!(
        w.documents.requests(),
        [DocumentRequest::Save {
            buffer_id: 8,
            version: 1,
            sequence: 2,
            path: None
        }]
    );
    w.apply_document(
        DocumentEvent::Saved {
            buffer_id: 8,
            sequence: 2,
            version: 1,
        },
        &terminal.state,
    )
    .unwrap();
    assert!(matches!(
        w.active_surface(),
        PaneSurface::Document { buffer_id: 7 }
    ));
}

#[test]
fn an_edit_in_the_current_file_or_excerpt_keeps_the_view_and_background_results_preserve_focus() {
    let mut terminal = terminal();
    let w = &mut terminal.workbench;
    let source = w.active_document(&terminal.state);
    w.open_project_edits(transaction(&[7]), &terminal.state, true);
    assert_eq!(w.active_document(&terminal.state), source);
    assert!(matches!(
        w.open_project_edits(transaction(&[7, 8]), &terminal.state, false)
            .as_slice(),
        [Effect::Notice(_)]
    ));
    assert_eq!(w.active_document(&terminal.state), source);
    assert_eq!(w.stack_documents(), BTreeSet::from([7, 8]));
    let result = w.stack.layers[&1][0].id;
    native(w, &terminal.state, "stack.open-manager");
    native(w, &terminal.state, "data.goto-last");
    w.native(
        "stack.move-to",
        json!({"argument":"1"}),
        &terminal.state,
        &mut Vec::new(),
    )
    .unwrap();
    let current = w.active_document(&terminal.state);
    assert_ne!(current, source);
    w.open_project_edits(transaction(&[7]), &terminal.state, true);
    assert_eq!(w.active_document(&terminal.state), current);
    assert_eq!(w.stack_top(1), Some(result));
}

fn revision(offset: usize, project: Option<ProjectTransactionId>) -> HistoryRevision {
    let selection = DocumentSelection {
        ranges: vec![TextRange {
            anchor: offset,
            head: offset + 1,
        }],
        primary: 0,
    };
    HistoryRevision {
        project,
        changes: vec![DocumentChange {
            start: offset,
            end: offset + 1,
            insert: "U".into(),
        }],
        before: selection.clone(),
        after: selection,
    }
}

fn with_history(root: &str, offset: usize, project: Option<ProjectTransactionId>) -> Terminal {
    let mut terminal = terminal();
    let mut edits = transaction(&[7, 8]);
    edits.documents[0].version = 2;
    let DocumentEvent::Snapshot(mut source) = snapshot(7) else {
        unreachable!()
    };
    source.version = 2;
    source.text = root.to_owned();
    source.text.replace_range(offset..=offset, "U");
    source.history = DocumentHistory {
        root: Some(root.into()),
        current: 1,
        revisions: vec![revision(offset, project)],
        ..Default::default()
    };
    terminal
        .workbench
        .apply_document(DocumentEvent::Snapshot(source), &terminal.state)
        .unwrap();
    terminal
        .workbench
        .open_project_edits(edits, &terminal.state, true);
    load_other(&mut terminal);
    terminal
}

#[test]
fn split_results_undo_and_redo_the_inline_edit_and_the_original_project_in_history_order() {
    use ProjectHistoryDirection::{Redo, Undo};

    let original = ProjectTransactionId(42);
    let mut terminal = with_history("source", 2, Some(original));
    let first = active(&terminal);
    terminal.native("vsplit");
    let second = active(&terminal);
    let mut inline = transaction(&[7]);
    inline.id = ProjectTransactionId(43);
    inline.documents[0].version = 3;
    let DocumentEvent::Snapshot(mut source) = snapshot(7) else {
        unreachable!()
    };
    source.version = 3;
    source.text = "soUUce".into();
    source.history = DocumentHistory {
        root: Some("source".into()),
        current: 2,
        revisions: vec![revision(2, Some(original)), revision(3, Some(inline.id))],
        ..Default::default()
    };
    terminal
        .workbench
        .apply_document(DocumentEvent::Snapshot(source.clone()), &terminal.state)
        .unwrap();
    terminal
        .workbench
        .open_project_edits(inline.clone(), &terminal.state, true);
    assert_eq!(active(&terminal), second);
    terminal.native("focus-next");
    assert_eq!(active(&terminal), first);

    for (key, direction, expected, current, contents) in [
        ("u", Undo, inline.id, 1, "soUrce"),
        ("u", Undo, original, 0, "source"),
        ("U", Redo, original, 1, "soUrce"),
        ("U", Redo, inline.id, 2, "soUUce"),
    ] {
        assert!(matches!(
            terminal.key(key).as_slice(),
            [Effect::Command(CommandAction::ProjectHistory { transaction, direction: actual })]
                if *transaction == expected && *actual == direction
        ));
        source.version += 1;
        source.history.current = current;
        source.text = contents.into();
        terminal
            .workbench
            .apply_document(DocumentEvent::Snapshot(source.clone()), &terminal.state)
            .unwrap();
        let mut receipt = if expected == original {
            transaction(&[7, 8])
        } else {
            inline.clone()
        };
        receipt.documents[0].version = source.version;
        assert!(
            terminal
                .workbench
                .project_history_changed(&receipt)
                .is_empty()
        );
        assert_eq!(active(&terminal), first);
    }
}

#[test]
fn counted_undo_rejects_another_project_or_a_hidden_change_before_undoing_visible_typing() {
    for (mut terminal, expected) in [
        (
            with_history("source", 2, Some(ProjectTransactionId(41))),
            "so!Urce",
        ),
        (
            with_history("source\na\nb\nhidden", 11, None),
            "so!urce\na\nb\nUidden",
        ),
    ] {
        for key in ["i", "!", "Esc", "2"] {
            terminal.key(key);
        }
        assert!(
            terminal
                .workbench
                .key("u", &terminal.state, terminal.width)
                .is_err()
        );
        assert_eq!(
            terminal.workbench.documents.text(7).unwrap().text(),
            expected
        );
        assert!(terminal.key("u").is_empty());
        assert_eq!(
            terminal.workbench.documents.text(7).unwrap().text(),
            expected.replace('!', "")
        );
        assert!(
            terminal
                .workbench
                .key("u", &terminal.state, terminal.width)
                .is_err()
        );
    }
}

#[test]
fn counted_undo_stops_at_the_project_revision_and_dispatches_one_group_request() {
    let mut terminal = with_history("source", 2, Some(ProjectTransactionId(42)));
    for key in ["i", "!", "Esc", "3"] {
        terminal.key(key);
    }
    assert!(matches!(
        terminal.key("u").as_slice(),
        [Effect::Command(CommandAction::ProjectHistory {
            transaction: ProjectTransactionId(42),
            direction: ProjectHistoryDirection::Undo
        })]
    ));
    assert_eq!(
        terminal.workbench.documents.text(7).unwrap().text(),
        "soUrce"
    );
}

#[test]
fn restoring_the_workspace_recovers_the_active_excerpt_when_its_document_arrives() {
    let mut terminal = terminal();
    terminal.height = 5;
    terminal
        .workbench
        .open_project_edits(transaction(&[7, 8]), &terminal.state, true);
    load_other(&mut terminal);
    terminal.key("}");
    let row = cell(&terminal.render(), "abcdefghi");
    let saved = terminal.workbench.workspace_view(&terminal.state);
    terminal.workbench = Workbench::default();
    terminal.workbench.synchronize(&terminal.state);
    terminal.workbench.restore(&saved, &terminal.state).unwrap();
    assert_eq!(terminal.workbench.stack_documents(), BTreeSet::from([7, 8]));
    load_other(&mut terminal);
    let current = active(&terminal);
    assert_eq!(current.buffer_id, 8);
    assert_eq!(
        terminal.workbench.documents.position(8, current.view_id),
        Some((0, 2))
    );
    assert_eq!(cell(&terminal.render(), "abcdefghi"), row);
}

#[test]
fn deleting_the_newline_before_a_hidden_line_leaves_the_source_intact() {
    let mut terminal = terminal();
    terminal
        .workbench
        .open_project_edits(transaction(&[7, 8]), &terminal.state, true);
    let DocumentEvent::Snapshot(mut other) = snapshot(8) else {
        unreachable!()
    };
    let content = "first\na\n\nhidden\nlast";
    other.text = content.into();
    terminal
        .workbench
        .apply_document(DocumentEvent::Snapshot(other), &terminal.state)
        .unwrap();
    terminal.key("g");
    terminal.key("e");
    let end = active(&terminal);
    assert_eq!(end.buffer_id, 8);
    assert_eq!(
        terminal.workbench.documents.position(8, end.view_id),
        Some((2, 0))
    );
    assert!(
        terminal
            .workbench
            .key("d", &terminal.state, terminal.width)
            .is_err()
    );
    assert_eq!(
        terminal.workbench.documents.text(8).unwrap().text(),
        content
    );
    assert_eq!(terminal.workbench.documents.modified(8), Some(false));
    terminal.key("g");
    terminal.key("g");
    let start = active(&terminal);
    assert_eq!(start.buffer_id, 7);
    assert_eq!(
        terminal.workbench.documents.position(7, start.view_id),
        Some((0, 0))
    );
}

fn references() -> ReferencePages {
    ReferencePages {
        locations: Vec::new(),
        versions: Default::default(),
        previous: Vec::new(),
        start: 0,
        next: None,
    }
}

#[test]
fn returning_to_a_released_reference_document_accepts_its_new_buffer() {
    use zess_protocol::{
        ClientMessage,
        resource::{PositionEncoding, ReferenceLocation, ResourceRequest},
    };

    let mut terminal = terminal();
    terminal.state.buffers[1].modified = false;
    let pages = ReferencePages {
        locations: ["other.rs", "source.rs"]
            .map(|path| ReferenceLocation {
                path: std::path::Path::new("/project").join(path),
                start: (0, 2),
                end: (0, 4),
                encoding: PositionEncoding::Utf16,
            })
            .into(),
        versions: [(9, 1), (7, 1)].into(),
        previous: vec![0],
        start: 1,
        next: None,
    };
    let document = |buffer_id| DocumentRanges {
        buffer_id,
        version: 1,
        modified_before_edit: false,
        ranges: std::iter::once(2..4).collect(),
    };
    let workbench = &mut terminal.workbench;
    workbench
        .open_references(CursorNavigation::Move, pages, vec![document(7)])
        .unwrap();
    native(workbench, &terminal.state, "project-results.previous-page");
    let request = workbench
        .pages
        .take_requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Resource {
                request: ResourceRequest::ResolveResults { request_id, .. },
            } => Some(request_id),
            _ => None,
        })
        .unwrap();
    workbench
        .results_resolved(
            request,
            Ok(vec![document(8)]),
            Some(zess_protocol::resource::ResultCursor::References(1)),
            &terminal.state,
        )
        .unwrap();
    let DocumentEvent::Snapshot(mut other) = snapshot(8) else {
        unreachable!()
    };
    other.path = Some("/project/other.rs".into());
    workbench
        .apply_document(DocumentEvent::Snapshot(other), &terminal.state)
        .unwrap();
    assert_eq!(active(&terminal).buffer_id, 8);
}

#[test]
fn references_keep_same_line_matches_and_return_from_the_full_source_to_the_second_document() {
    let mut terminal = terminal();
    let origin = terminal.workbench.begin_jump();
    terminal
        .workbench
        .open_references(
            origin,
            references(),
            vec![
                DocumentRanges {
                    modified_before_edit: false,
                    buffer_id: 7,
                    version: 1,
                    ranges: vec![0..2, 3..5],
                },
                DocumentRanges {
                    modified_before_edit: false,
                    buffer_id: 8,
                    version: 1,
                    ranges: vec![2..4, 5..7],
                },
            ],
        )
        .unwrap();
    load_other(&mut terminal);
    let page = active(&terminal).view_id;
    let frame = terminal.render();
    let highlighted: String = frame
        .rows
        .iter()
        .flat_map(|row| &row.spans)
        .filter(|span| {
            matches!(
                span.style.as_str(),
                zess_ui::MATCH_STYLE | zess_ui::SELECTION_MATCH_STYLE
            )
        })
        .map(|span| span.text.as_str())
        .collect();
    assert_eq!(highlighted, "sorccdfg");

    terminal.key("}");
    assert_eq!(terminal.workbench.documents.position(7, page), Some((0, 3)));
    terminal.key("}");
    assert_eq!(
        active(&terminal),
        DocumentPane {
            buffer_id: 8,
            view_id: page
        }
    );
    terminal.key("g");
    terminal.key("f");
    assert_eq!(
        active(&terminal),
        DocumentPane {
            buffer_id: 8,
            view_id: 1
        }
    );
    assert_eq!(terminal.workbench.documents.position(8, 1), Some((0, 2)));
    terminal.key("C-o");
    assert_eq!(
        active(&terminal),
        DocumentPane {
            buffer_id: 8,
            view_id: page
        }
    );
    assert_eq!(terminal.workbench.documents.position(8, page), Some((0, 2)));
}

#[test]
fn references_cannot_undo_a_code_action_or_absorb_it_as_an_inline_edit() {
    let mut terminal = with_history("source", 2, Some(ProjectTransactionId(42)));
    let origin = terminal.workbench.begin_jump();
    terminal
        .workbench
        .open_references(
            origin,
            references(),
            vec![DocumentRanges {
                modified_before_edit: false,
                buffer_id: 7,
                version: 2,
                ranges: vec![0..2, 2..4],
            }],
        )
        .unwrap();
    let page = active(&terminal);
    assert!(
        terminal
            .workbench
            .key("u", &terminal.state, terminal.width)
            .is_err()
    );
    assert_eq!(
        terminal.workbench.documents.text(7).unwrap().text(),
        "soUrce"
    );
    let mut action = transaction(&[7]);
    action.id = ProjectTransactionId(43);
    action.documents[0].version = 2;
    terminal
        .workbench
        .open_project_edits(action, &terminal.state, true);
    assert_ne!(active(&terminal), page);
    terminal.key("C-o");
    assert_eq!(active(&terminal), page);
}
