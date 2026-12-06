use unicode_width::UnicodeWidthStr;
use zess_git::patch::PatchRow;
use zess_protocol::{
    TextRange,
    document::{DocumentEvent, DocumentRequest, DocumentSnapshot},
    workspace_view::DocumentViewState,
};

use super::*;

#[test]
fn a_hunk_under_the_old_side_cursor_can_be_staged_and_restored_in_either_layout() {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let baseline = "before\nold first\nold second\ncontext\nindex tail\n";
    let current = "before\nnew first\nnew second\ncontext\nlive tail\n";
    for layout in [Layout::Split, Layout::Unified] {
        let mut editor = Editor::comparison(
            pane,
            GitComparison::Unstaged {
                target: DiffTarget {
                    path: "note.txt".into(),
                    original_path: None,
                },
                baseline: IndexSnapshot {
                    index: serde_json::from_value(serde_json::json!({
                        "index": "/repo/.git/index",
                        "path": "note.txt",
                        "entry": null,
                    }))
                    .unwrap(),
                    text: baseline.into(),
                },
            },
        );
        let mut documents = Documents::default();
        documents.open(pane.buffer_id);
        assert_eq!(
            documents.requests(),
            [DocumentRequest::Read {
                buffer_id: pane.buffer_id
            }]
        );
        documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
            buffer_id: pane.buffer_id,
            version: 1,
            modified: false,
            readonly: false,
            language: None,
            path: None,
            text: current.into(),
            history: zess_protocol::document::DocumentHistory::default(),
        }));
        documents
            .edit(pane.buffer_id, pane.view_id, |_| Ok(TextEffect::default()))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !editor.poll_comparison(&documents) {
            assert!(
                std::time::Instant::now() < deadline,
                "Git comparison did not finish"
            );
            std::thread::yield_now();
        }

        editor.layout = layout;
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: 64,
            height: 10,
        };
        let mut frame = Frame {
            width: u16::try_from(area.width).expect("the fixture area fits the terminal width"),
            height: u16::try_from(area.height).expect("the fixture area fits the terminal height"),
            rows: vec![FrameRow::default(); area.height],
            ..Frame::default()
        };
        editor.render(&mut frame, area, true, &mut documents, "Loading");
        let (row, column) = frame
            .rows
            .iter()
            .enumerate()
            .find_map(|(row, content)| {
                let text: String = content
                    .spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect();
                let offset = text.find("old second")?;
                Some((row, text[..offset].width()))
            })
            .expect("the second deleted line should be visible");
        let click = MouseEvent {
            kind: MouseKind::Press,
            row: u16::try_from(row).expect("the fixture row fits the terminal height"),
            column: u16::try_from(column).expect("the fixture column fits the terminal width"),
        };
        assert!(editor.mouse(&click, 3, &mut documents).unwrap());
        assert_eq!(
            editor.cursor_hunk_side(&documents),
            Some(DiffSide::Unstaged)
        );

        editor.stage_hunk(&mut documents).unwrap();
        let requests = documents.requests();
        let [DocumentRequest::Stage { request, .. }] = requests.as_slice() else {
            panic!("expected a stage request for the hunk, got {requests:?}");
        };
        assert_eq!(request.lines, std::slice::from_ref(&(1..=2)));
        assert_eq!(documents.text(pane.buffer_id).unwrap().text(), current);

        editor.restore_hunk(&mut documents).unwrap();
        assert_eq!(
            documents.text(pane.buffer_id).unwrap().text(),
            "before\nold first\nold second\ncontext\nlive tail\n"
        );
        documents
            .execute(pane.buffer_id, pane.view_id, zess_text::TextCommand::Undo)
            .unwrap();
        assert_eq!(documents.text(pane.buffer_id).unwrap().text(), current);
    }
}

#[test]
fn project_diff_jumps_to_words_on_the_visible_source_rows() {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let baseline = "before\nprevious\nvisible\nfollowing\n";
    let current = "before\nprevious\nvisible\nadded\nfollowing\n";
    let mut editor = Editor::comparison(
        pane,
        GitComparison::Staged {
            target: DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            },
            baseline: baseline.into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    let mut documents = Documents::default();
    documents.open(pane.buffer_id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: true,
        language: None,
        path: None,
        text: current.into(),
        history: zess_protocol::document::DocumentHistory::default(),
    }));
    editor.compared_document = documents.text(pane.buffer_id).map(ComparedDocument::new);
    editor.changes = AlignedChange::project(compare_lines(baseline, current)).into();
    editor.baseline_focused = true;
    let area = PreviewArea {
        x: 0,
        y: 0,
        width: 48,
        height: 2,
    };

    for layout in [Layout::Split, Layout::Unified] {
        // Scrolling the section leaves the original-side cursor below the visible rows.
        editor.index.goto_line(BASELINE_VIEW, 3);
        let mut frame = Frame {
            width: u16::try_from(area.width).expect("the fixture area fits the terminal width"),
            height: u16::try_from(area.height).expect("the fixture area fits the terminal height"),
            rows: vec![FrameRow::default(); area.height],
            ..Frame::default()
        };
        editor.render_section(
            &mut frame,
            area,
            &mut documents,
            layout,
            2,
            true,
            None,
            None,
        );
        editor
            .index
            .execute_command(BASELINE_VIEW, "text.goto-word")
            .unwrap();
        frame.rows.fill(FrameRow::default());
        editor.render_section(
            &mut frame,
            area,
            &mut documents,
            layout,
            2,
            true,
            None,
            None,
        );

        assert!(
            frame.rows[0]
                .spans
                .iter()
                .any(|span| span.text == "aa" && span.style == "ui.virtual.jump-label")
        );
        editor.index.input_text(BASELINE_VIEW, "a").unwrap();
        editor.index.input_text(BASELINE_VIEW, "a").unwrap();
        let selection = editor.index.view(BASELINE_VIEW).selection().primary();
        let start = baseline.find("visible").unwrap();
        assert_eq!(
            (selection.from(), selection.to()),
            (start, start + "visible".len())
        );
    }
}

#[test]
fn project_diff_projects_a_readonly_selection_onto_its_visible_cells() {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let baseline = "old\r\n\t界x\r\n";
    let current = "new-new\r\n\t界x\r\n";
    let mut editor = Editor::comparison(
        pane,
        GitComparison::Staged {
            target: DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            },
            baseline: baseline.into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    let mut documents = Documents::default();
    documents.open(pane.buffer_id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: true,
        language: None,
        path: None,
        text: current.into(),
        history: zess_protocol::document::DocumentHistory::default(),
    }));
    editor.compared_document = documents.text(pane.buffer_id).map(ComparedDocument::new);
    editor.changes = AlignedChange::project(compare_lines(baseline, current)).into();
    let area = PreviewArea {
        x: 0,
        y: 0,
        width: 48,
        height: 3,
    };
    let mut frame = Frame {
        width: u16::try_from(area.width).expect("the fixture area fits the terminal width"),
        height: u16::try_from(area.height).expect("the fixture area fits the terminal height"),
        rows: vec![FrameRow::default(); area.height],
        ..Frame::default()
    };
    let local = editor.index.view(BASELINE_VIEW).selection().primary();
    editor.render_section(
        &mut frame,
        area,
        &mut documents,
        Layout::Unified,
        0,
        false,
        Some(&(SectionSource::Baseline, 1..10)),
        None,
    );

    let selected_text = |row: usize| {
        frame.rows[row]
            .spans
            .iter()
            .filter(|span| matches!(span.style.as_str(), "selection" | "diff.deleted.selected"))
            .map(|span| span.text.as_str())
            .collect::<String>()
    };
    assert_eq!(selected_text(0), "ld ");
    assert_eq!(selected_text(1), "");
    assert_eq!(selected_text(2), "    界x ");
    assert_eq!(frame.cursor, None);
    assert_eq!(
        editor.index.view(BASELINE_VIEW).selection().primary(),
        local
    );

    for (column, baseline_offset, current_offset) in [(7, 5, 9), (9, 6, 10), (20, 8, 12)] {
        let event = MouseEvent {
            kind: MouseKind::Drag,
            column,
            row: 2,
        };
        assert_eq!(
            editor.section_hit(&event, Some(SectionSource::Baseline)),
            Some((SectionSource::Baseline, baseline_offset))
        );
        assert_eq!(
            editor.section_hit(&event, None),
            Some((SectionSource::Current, current_offset))
        );
    }

    let gutter = MouseEvent {
        kind: MouseKind::Press,
        column: 2,
        row: 2,
    };
    assert!(editor.section_hit(&gutter, None).is_none());
}

#[test]
fn unstaging_a_cursor_hunk_uses_the_whole_hunk_even_with_a_partial_selection() {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let rows = PatchRow(4)..=PatchRow(8);
    let mut editor = Editor::comparison(
        pane,
        GitComparison::Staged {
            target: DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            },
            baseline: "one\ntwo\n".into(),
            patch_revision: Some(2),
            hunks: vec![StagedHunk {
                change: LineChange {
                    original: 0..2,
                    modified: 0..2,
                },
                rows: rows.clone(),
            }],
        },
    );
    let mut documents = Documents::default();
    documents.open(pane.buffer_id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: true,
        language: None,
        path: None,
        text: "changed one\nchanged two\n".into(),
        history: zess_protocol::document::DocumentHistory::default(),
    }));

    let mut selection = DocumentViewState {
        ranges: vec![TextRange { anchor: 0, head: 4 }],
        primary: 0,
        mode: "select".into(),
        scroll: 0,
        horizontal_scroll: 0,
    };
    documents
        .restore_view(pane.buffer_id, pane.view_id, &selection)
        .unwrap();
    assert_eq!(
        editor.staged_hunk_patch(&documents).unwrap().rows,
        [rows.clone()]
    );
    assert!(
        editor
            .staged_patch(&documents)
            .unwrap_err()
            .to_string()
            .contains("select the entire staged hunk")
    );

    selection.ranges[0].head = 13;
    documents
        .restore_view(pane.buffer_id, pane.view_id, &selection)
        .unwrap();
    assert_eq!(
        editor.staged_patch(&documents).unwrap().rows,
        [rows.clone()]
    );

    editor.baseline_focused = true;
    editor.index.goto_line(BASELINE_VIEW, 1);
    assert_eq!(editor.staged_hunk_patch(&documents).unwrap().rows, [rows]);
}

#[test]
fn a_staged_deletion_of_repeated_text_is_rendered_at_its_patch_position() {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let mut documents = Documents::default();
    documents.open(pane.buffer_id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: pane.buffer_id,
        version: 1,
        modified: false,
        readonly: true,
        language: None,
        path: None,
        text: "first\nrepeat\nlast\n".into(),
        history: zess_protocol::document::DocumentHistory::default(),
    }));
    documents
        .edit(pane.buffer_id, pane.view_id, |_| Ok(TextEffect::default()))
        .unwrap();

    // Either occurrence can be removed to produce the same Index text.
    for deleted in [1, 2] {
        let rows = PatchRow(4 + deleted)..=PatchRow(4 + deleted);
        let mut editor = Editor::comparison(
            pane,
            GitComparison::Staged {
                target: DiffTarget {
                    path: "note.txt".into(),
                    original_path: None,
                },
                baseline: "first\nrepeat\nrepeat\nlast\n".into(),
                patch_revision: Some(2),
                hunks: vec![StagedHunk {
                    change: LineChange {
                        original: deleted..deleted + 1,
                        modified: deleted..deleted,
                    },
                    rows: rows.clone(),
                }],
            },
        );
        assert!(editor.poll_comparison(&documents));
        editor.layout = Layout::Unified;
        editor.baseline_focused = true;
        editor.index.goto_line(BASELINE_VIEW, deleted);
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: 32,
            height: 8,
        };
        let mut frame = Frame {
            width: u16::try_from(area.width).expect("the fixture area fits the terminal width"),
            height: u16::try_from(area.height).expect("the fixture area fits the terminal height"),
            rows: vec![FrameRow::default(); area.height],
            ..Frame::default()
        };
        editor.render(&mut frame, area, true, &mut documents, "Loading");
        let (_, row) = frame
            .cursor
            .expect("the focused deleted line should be visible");
        assert!(
            frame.rows[row as usize]
                .spans
                .iter()
                .any(|span| span.style == "diff.deleted")
        );
        assert_eq!(editor.staged_hunk_patch(&documents).unwrap().rows, [rows]);
    }
}
