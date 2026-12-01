use zess_git::patch::PatchRow;
use zess_protocol::{
    TextRange,
    document::{DocumentEvent, DocumentSnapshot},
    workspace_view::DocumentViewState,
};

use super::*;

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
