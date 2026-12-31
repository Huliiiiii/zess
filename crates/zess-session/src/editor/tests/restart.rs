use super::*;
use zess_protocol::{
    TextRange,
    document::DocumentChange,
    workspace_view::{
        Axis, DocumentPanes, DocumentViewState, Layer, LayerContent, ProjectPosition, WorkspaceView,
    },
};

#[test]
fn restarted_panes_and_diff_positions_follow_reopened_files() {
    let fixture = Fixture::new();
    let a = fixture.write("a.txt", "first\n");
    let b = fixture.write("b.txt", "second\n");
    let mut previous = fixture.session(&[b.clone(), a.clone()]);
    let old = previous.snapshot().workspace;
    let mut panes = DocumentPanes::new(31, old.buffers[0]);
    let (left, right) = panes.split(Axis::Vertical);
    panes.set_buffer(right.view_id, old.buffers[1]);
    let position = DocumentViewState {
        ranges: vec![TextRange { anchor: 1, head: 4 }],
        primary: 0,
        mode: "select".into(),
        scroll: 7,
        horizontal_scroll: 3,
        wrapped_anchor: None,
    };
    let view = WorkspaceView {
        text_panes: Some(panes),
        stacks: BTreeMap::from([
            (
                left.view_id,
                vec![Layer {
                    id: 1,
                    temporary: false,
                    content: LayerContent::Document {
                        buffer_id: old.buffers[0],
                        position: Some(position.clone()),
                    },
                }],
            ),
            (
                right.view_id,
                vec![Layer {
                    id: 2,
                    temporary: false,
                    content: LayerContent::ProjectDiff {
                        buffer_ids: vec![old.buffers[1]],
                        position: ProjectPosition {
                            documents: BTreeMap::from([(old.buffers[1], position.clone())]),
                            ..ProjectPosition::default()
                        },
                    },
                }],
            ),
        ]),
        layer_watermark: 2,
        ..WorkspaceView::default()
    };
    let saved = previous.restart_workspace(Some(&view), false).unwrap();
    let payload = serde_json::to_vec(&saved).unwrap();

    let mut next = fixture.session(&[]);
    let restored = next
        .restore_workspace(serde_json::from_slice(&payload).unwrap())
        .unwrap()
        .unwrap();
    let workspace = next.snapshot().workspace;
    let first = workspace.buffers[0];
    let second = workspace.buffers[1];
    assert_eq!(next.document(first).unwrap().path(), Some(b.as_path()));
    assert_eq!(next.document(second).unwrap().path(), Some(a.as_path()));
    assert_eq!(workspace.current, Some(first));
    let panes = restored.text_panes.unwrap();
    assert_eq!(panes.active().view_id, right.view_id);
    assert_eq!(panes.get(left.view_id).unwrap().buffer_id, first);
    assert_eq!(panes.active().buffer_id, second);
    assert_eq!(
        restored.stacks[&left.view_id][0].content,
        LayerContent::Document {
            buffer_id: first,
            position: Some(position.clone()),
        }
    );
    let LayerContent::ProjectDiff {
        buffer_ids,
        position: diff,
    } = &restored.stacks[&right.view_id][0].content
    else {
        panic!("missing project diff");
    };
    assert_eq!(buffer_ids, &[second]);
    assert_eq!(diff.documents[&second], position);
}

#[test]
fn restart_restores_new_files_and_unlisted_scratch_edits_without_writing_to_disk() {
    let fixture = Fixture::new();
    let new_file = fixture.0.join("new.txt");
    let empty = fixture.0.join("empty.txt");
    let mut previous = fixture.session(&[new_file.clone(), empty.clone()]);
    for key in ["i", "!", "Esc"] {
        previous.input(key);
    }
    let hidden = previous.add_scratch_buffer();
    previous
        .edit_document(
            hidden,
            &[DocumentChange {
                start: 0,
                end: 0,
                insert: "scratch".into(),
            }],
            None,
        )
        .unwrap();
    let saved = previous.restart_workspace(None, false).unwrap();
    let payload = serde_json::to_vec(&saved).unwrap();

    let mut next = fixture.session(&[]);
    next.restore_workspace(serde_json::from_slice(&payload).unwrap())
        .unwrap();
    let workspace = next.snapshot().workspace;
    let [named, blank, scratch] = workspace.buffers[..] else {
        panic!("expected both new files and the hidden scratch buffer");
    };
    assert_eq!(workspace.current, Some(named));
    let named = next.document(named).unwrap();
    assert_eq!(named.path(), Some(new_file.as_path()));
    assert_eq!(named.text(), "!");
    assert!(named.modified());
    let blank = next.document(blank).unwrap();
    assert_eq!(blank.path(), Some(empty.as_path()));
    assert!(!blank.modified());
    let scratch = next.document(scratch).unwrap();
    assert_eq!(scratch.path(), None);
    assert_eq!(scratch.text(), "scratch");
    assert!(scratch.modified());
    assert!(!new_file.exists());
    assert!(!empty.exists());
}

#[test]
fn restart_preserves_the_save_conflict_when_a_file_changes_during_handoff() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "saved");
    let mut previous = fixture.session(std::slice::from_ref(&path));
    let buffer = previous.snapshot().workspace.current.unwrap();
    previous
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 0,
                end: 5,
                insert: String::new(),
            }],
            None,
        )
        .unwrap();
    let saved = previous.restart_workspace(None, false).unwrap();
    let payload = serde_json::to_vec(&saved).unwrap();
    let documents =
        serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["documents"].take();
    assert!(serde_json::from_value::<BTreeMap<u64, Option<PathBuf>>>(documents).is_err());
    fs::write(&path, "external").unwrap();

    let mut next = fixture.session(&[]);
    next.restore_workspace(serde_json::from_slice(&payload).unwrap())
        .unwrap();
    let current = next.snapshot().workspace.current.unwrap();
    let document = next.document_snapshot(current).unwrap();
    assert_eq!(document.text, "");
    assert!(document.modified);
    assert_eq!(document.history.saved, None);
    assert!(document.history.revisions.is_empty());
    assert!(next.save_document(current, document.version, None).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "external");
    fs::write(&path, "saved").unwrap();
    next.save_document(current, document.version, None).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "");
    assert!(!next.modified());
}

#[test]
fn unsaved_edits_in_a_private_file_layer_block_restart() {
    let fixture = Fixture::new();
    fixture.write("note.txt", "source");
    let mut previous = fixture.session(&[]);
    previous
        .open_file_layer(previous.client_state.focus, "note.txt", 0)
        .unwrap();
    for key in ["i", "!", "Esc"] {
        previous.input(key);
    }
    assert!(previous.modified());
    assert!(previous.restart_workspace(None, false).is_err());
    assert!(previous.restart_workspace(None, true).is_ok());
}

#[test]
fn forced_restart_reopens_the_saved_file_without_the_unsaved_edit() {
    let fixture = Fixture::new();
    let file = fixture.write("note.txt", "saved\n");
    let mut previous = fixture.session(&[file]);
    for key in ["i", "!", "Esc"] {
        previous.input(key);
    }
    assert!(previous.modified());
    let saved = previous.restart_workspace(None, true).unwrap();

    let mut next = fixture.session(&[]);
    assert!(next.restore_workspace(saved).unwrap().is_none());
    let current = next.snapshot().workspace.current.unwrap();
    assert_eq!(next.document(current).unwrap().text(), "saved\n");
}
