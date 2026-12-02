use zess_git::patch::PatchRow;
use zess_protocol::{
    TextRange,
    document::{DocumentEvent, DocumentSnapshot},
    workspace_view::DocumentViewState,
};

use super::*;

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
        history: Default::default(),
    }));
    editor.compared_version = Some(documents.text(pane.buffer_id).unwrap().version());
    editor.changes = AlignedChange::project(compare_lines(baseline, current));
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
        editor.render_section(&mut frame, area, &mut documents, layout, 2, true, "");
        editor
            .index
            .execute_command(BASELINE_VIEW, "text.goto-word")
            .unwrap();
        frame.rows.fill(FrameRow::default());
        editor.render_section(&mut frame, area, &mut documents, layout, 2, true, "");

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
fn unstaging_rejects_a_partial_selection_of_a_hunk() {
    let pane = DocumentPane {
        buffer_id: 7,
        view_id: 1,
    };
    let rows = PatchRow(4)..=PatchRow(8);
    let editor = Editor::comparison(
        pane,
        GitComparison::Staged {
            target: DiffTarget {
                path: "note.txt".into(),
                original_path: None,
            },
            baseline: "one\ntwo\n".into(),
            patch_revision: Some(2),
            hunks: vec![StagedHunk {
                lines: 0..=1,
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
    assert_eq!(editor.staged_patch(&documents).unwrap().rows, [rows]);
}
