use zess_protocol::TextRange;
use zess_protocol::document::{
    DocumentChange, DocumentEvent, DocumentHistoryAction, DocumentRequest, DocumentSelection,
    DocumentSnapshot,
};
use zess_text::{TextBuffer, TextCommand};

use super::*;

fn attach_with_documents(
    server: &Server,
    client: &str,
    files: Vec<String>,
    initial_documents: bool,
) -> (
    UnixStream,
    BufReader<UnixStream>,
    SessionSnapshot,
    Vec<DocumentSnapshot>,
) {
    let AttachedClient {
        stream,
        reader,
        state,
        documents,
        ..
    } = server.attach(
        client,
        AttachOptions {
            files,
            initial_documents,
            ..AttachOptions::default()
        },
    );
    (stream, reader, state, documents)
}

fn focused_document(state: &SessionSnapshot) -> u64 {
    state
        .views
        .iter()
        .find(|v| Some(v.view_id) == state.focused_view)
        .unwrap()
        .buffer_id
}

fn attach(
    server: &Server,
    client: &str,
    files: Vec<String>,
) -> (UnixStream, BufReader<UnixStream>, u64) {
    let (stream, reader, state, documents) = attach_with_documents(server, client, files, false);
    assert_eq!(
        documents,
        [] as [zess_protocol::document::DocumentSnapshot; 0]
    );
    (stream, reader, focused_document(&state))
}

fn send(stream: &mut UnixStream, request: DocumentRequest) {
    for part in request.into_wire_requests() {
        framing::write(stream, &ClientMessage::Document(part)).unwrap();
    }
}

pub(super) fn event(reader: &mut BufReader<UnixStream>) -> DocumentEvent {
    let mut decoder = zess_protocol::document::DocumentStream::default();
    loop {
        if let ServerMessage::Document(part) = receive(reader)
            && let Some(event) = decoder.receive(part)
        {
            return event;
        }
    }
}

pub(super) fn read_document(
    stream: &mut UnixStream,
    reader: &mut BufReader<UnixStream>,
    buffer_id: u64,
) -> DocumentSnapshot {
    send(stream, DocumentRequest::Read { buffer_id });
    let DocumentEvent::Snapshot(snapshot) = event(reader) else {
        panic!("reading document {buffer_id} should return a snapshot");
    };
    assert_eq!(snapshot.buffer_id, buffer_id);
    snapshot
}

pub(super) fn first_insert(
    stream: &mut UnixStream,
    reader: &mut BufReader<UnixStream>,
    buffer_id: u64,
    insert: &str,
) {
    let document = read_document(stream, reader, buffer_id);
    send(
        stream,
        DocumentRequest::Edit {
            buffer_id,
            sequence: 1,
            base_version: document.version,
            origin: None,
            changes: vec![DocumentChange {
                start: 0,
                end: 0,
                insert: insert.to_owned(),
            }],
        },
    );
    assert!(matches!(
        event(reader),
        DocumentEvent::Applied {
            sequence: 1,
            modified: true,
            ..
        }
    ));
}

fn detach(mut stream: UnixStream, mut reader: BufReader<UnixStream>) {
    framing::write(&mut stream, &ClientMessage::Detach).unwrap();
    let mut trailing = String::new();
    reader.read_to_string(&mut trailing).unwrap();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The reconnect sequence carries the same document and edit group through its save revision, the later edit, and undo and redo in the reattached replica."
)]
fn reconnecting_preserves_user_undo_groups_and_saves_only_the_requested_revision() {
    let server = Server::start("keep");
    let path = server.root.join("notes");
    fs::write(&path, "猫").unwrap();
    let (mut stream, mut reader, buffer_id) =
        attach(&server, "editor", vec![path.to_string_lossy().into_owned()]);
    let initial = read_document(&mut stream, &mut reader, buffer_id);
    assert_eq!(initial.text, "猫");
    let insert = |sequence, base_version, start, value: &str| DocumentRequest::Edit {
        buffer_id,
        sequence,
        base_version,
        origin: None,
        changes: vec![DocumentChange {
            start,
            end: start,
            insert: value.to_owned(),
        }],
    };
    let first = insert(1, initial.version, 1, "犬");
    send(&mut stream, first.clone());
    // Discard the first receipt. A retry on the new connection must recover it.
    detach(stream, reader);

    let (mut stream, mut reader, reattached) = attach(&server, "editor", vec![]);
    assert_eq!(reattached, buffer_id);
    send(&mut stream, first);
    let DocumentEvent::Applied {
        version: v1,
        sequence: 1,
        ..
    } = event(&mut reader)
    else {
        panic!("missing edit receipt")
    };
    let second = insert(2, v1, 2, "🐱");
    send(&mut stream, second);
    let DocumentEvent::Applied { version: v2, .. } = event(&mut reader) else {
        panic!("missing edit receipt")
    };
    let point = |at| DocumentSelection {
        ranges: vec![TextRange {
            anchor: at,
            head: at,
        }],
        primary: 0,
    };
    send(
        &mut stream,
        DocumentRequest::History {
            buffer_id,
            sequence: 3,
            base_version: v2,
            action: DocumentHistoryAction::Commit {
                before: point(1),
                after: point(3),
            },
        },
    );
    let DocumentEvent::Applied {
        version: committed, ..
    } = event(&mut reader)
    else {
        panic!("missing commit receipt")
    };
    assert!(committed > v2);
    send(
        &mut stream,
        DocumentRequest::Save {
            buffer_id,
            sequence: 4,
            version: committed,
            path: None,
        },
    );
    let DocumentEvent::Saved { version: saved, .. } = event(&mut reader) else {
        panic!("missing save receipt")
    };
    assert!(saved > committed);
    send(&mut stream, insert(5, saved, 3, "!"));
    let later = loop {
        if let DocumentEvent::Applied {
            version,
            sequence: 5,
            ..
        } = event(&mut reader)
        {
            break version;
        }
    };
    send(
        &mut stream,
        DocumentRequest::Save {
            buffer_id,
            sequence: 6,
            version: saved,
            path: None,
        },
    );
    assert!(
        matches!(event(&mut reader), DocumentEvent::Conflict{current,..} if current.version==later && current.text=="猫犬🐱!")
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "猫犬🐱");
    detach(stream, reader);

    let (mut stream, mut reader, id) = attach(&server, "new terminal", vec![]);
    assert_eq!(id, buffer_id);
    let snapshot = read_document(&mut stream, &mut reader, buffer_id);
    let mut replica = TextBuffer::new(&snapshot.text);
    replica.restore_history(&snapshot.history).unwrap();
    replica.execute(1, TextCommand::Undo).unwrap();
    assert_eq!(replica.text(), "猫犬🐱");
    assert!(!replica.modified());
    replica.execute(1, TextCommand::Undo).unwrap();
    assert_eq!(replica.text(), "猫");
    replica.execute(1, TextCommand::Redo).unwrap();
    assert_eq!(replica.text(), "猫犬🐱");
}

#[test]
fn replaying_an_edit_preserves_its_receipt_after_another_client_saves() {
    let server = Server::start("keep");
    let path = server.root.join("notes");
    fs::write(&path, "a").unwrap();
    let (mut stream, mut reader, buffer_id) =
        attach(&server, "editor", vec![path.to_string_lossy().into_owned()]);
    let initial = read_document(&mut stream, &mut reader, buffer_id);
    let edit = DocumentRequest::Edit {
        buffer_id,
        sequence: 1,
        base_version: initial.version,
        changes: vec![DocumentChange {
            start: 1,
            end: 1,
            insert: "b".into(),
        }],
        origin: None,
    };
    send(&mut stream, edit.clone());
    let DocumentEvent::Applied {
        version,
        modified: true,
        ..
    } = event(&mut reader)
    else {
        panic!("expected an unsaved edit")
    };
    detach(stream, reader);

    let (mut stream, mut reader, _) = attach(&server, "another editor", vec![]);
    send(
        &mut stream,
        DocumentRequest::Save {
            buffer_id,
            sequence: 1,
            version,
            path: None,
        },
    );
    let DocumentEvent::Saved { version: saved, .. } = event(&mut reader) else {
        panic!("missing save receipt")
    };
    assert!(saved > version);
    detach(stream, reader);

    let (mut stream, mut reader, _) = attach(&server, "editor", vec![]);
    send(&mut stream, edit);
    assert_eq!(
        event(&mut reader),
        DocumentEvent::Applied {
            buffer_id,
            sequence: 1,
            version,
            modified: true,
        },
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "ab");
}

#[test]
fn an_initial_document_subscription_delivers_external_changes() {
    let server = Server::start("keep");
    let path = server.root.join("notes");
    let hidden = server.root.join("hidden");
    fs::write(&path, "before").unwrap();
    fs::write(&hidden, "not displayed").unwrap();
    let (mut stream, mut reader, state, documents) = attach_with_documents(
        &server,
        "subscriber",
        vec![
            hidden.to_string_lossy().into_owned(),
            path.to_string_lossy().into_owned(),
        ],
        true,
    );
    let [before] = documents.as_slice() else {
        panic!("expected the focused document")
    };
    let buffer_id = focused_document(&state);
    assert_eq!(before.buffer_id, buffer_id);
    assert_eq!(before.text, "before");
    fs::write(&path, "after").unwrap();
    let DocumentEvent::Snapshot(current) = event(&mut reader) else {
        panic!("expected file notification")
    };
    assert_eq!(current.buffer_id, buffer_id);
    assert_eq!(current.text, "after");
    send(
        &mut stream,
        DocumentRequest::Edit {
            buffer_id,
            sequence: 1,
            base_version: before.version,
            origin: None,
            changes: vec![DocumentChange {
                start: 0,
                end: 6,
                insert: "local".into(),
            }],
        },
    );
    assert!(
        matches!(event(&mut reader),DocumentEvent::Conflict{current:accepted,..} if accepted==current)
    );
}

#[test]
fn reattaching_includes_the_documents_of_a_saved_split() {
    use zess_protocol::workspace_view::{Axis, DocumentPanes, Layer, LayerContent, WorkspaceView};

    let server = Server::start("keep");
    fs::write(server.root.join("first"), "first pane").unwrap();
    fs::write(server.root.join("second"), "second pane").unwrap();
    fs::write(server.root.join("third"), "covered document").unwrap();
    let (mut stream, mut reader, state, _) = attach_with_documents(
        &server,
        "editor",
        vec!["first".into(), "second".into(), "third".into()],
        true,
    );
    let focused = focused_document(&state);
    let mut others = state
        .buffers
        .iter()
        .filter(|summary| {
            summary.id != focused
                && matches!(
                    summary.kind,
                    zess_protocol::BufferKind::Text { path: Some(_) }
                )
        })
        .map(|summary| summary.id);
    let other = others.next().unwrap();
    let covered = others.next().unwrap();
    let mut panes = DocumentPanes::new(state.focused_view.unwrap(), focused);
    let (_, new) = panes.split(Axis::Horizontal);
    panes.set_buffer(new.view_id, other);
    let stack = [covered, focused].map(|buffer_id| Layer {
        id: buffer_id,
        temporary: false,
        content: LayerContent::Document {
            buffer_id,
            position: None,
        },
    });
    framing::write(
        &mut stream,
        &ClientMessage::SaveWorkspaceView {
            view: WorkspaceView {
                text_panes: Some(panes),
                stacks: [(state.focused_view.unwrap(), stack.to_vec())].into(),
                ..Default::default()
            },
        },
    )
    .unwrap();
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::WorkspaceViewSaved
    ));
    detach(stream, reader);

    let (_, _, _, documents) = attach_with_documents(&server, "editor", Vec::new(), true);
    let mut contents = documents
        .iter()
        .map(|document| document.text.as_str())
        .collect::<Vec<_>>();
    contents.sort_unstable();
    assert_eq!(contents, ["covered document", "first pane", "second pane"]);
}

#[test]
fn saving_a_scratch_document_as_a_workspace_file_updates_its_path() {
    let server = Server::start("keep");
    let (mut stream, mut reader, buffer_id) = attach(&server, "writer", Vec::new());
    let before = read_document(&mut stream, &mut reader, buffer_id);
    assert_eq!(before.path, None);
    send(
        &mut stream,
        DocumentRequest::Edit {
            buffer_id,
            sequence: 1,
            base_version: before.version,
            origin: None,
            changes: vec![DocumentChange {
                start: 0,
                end: 0,
                insert: "written in the workspace".into(),
            }],
        },
    );
    let DocumentEvent::Applied { version, .. } = event(&mut reader) else {
        panic!("missing edit receipt")
    };
    send(
        &mut stream,
        DocumentRequest::Save {
            buffer_id,
            version,
            sequence: 2,
            path: Some("saved.txt".into()),
        },
    );
    let DocumentEvent::Saved {
        version: saved_version,
        ..
    } = event(&mut reader)
    else {
        panic!("missing save receipt")
    };
    assert!(saved_version > version);
    let DocumentEvent::Snapshot(saved) = event(&mut reader) else {
        panic!("missing renamed document")
    };
    let path = server.root.join("saved.txt");
    assert_eq!(saved.version, saved_version);
    assert_eq!(saved.path.as_deref(), path.to_str());
    assert!(!saved.modified);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "written in the workspace"
    );

    send(
        &mut stream,
        DocumentRequest::Save {
            buffer_id,
            version: saved_version,
            sequence: 3,
            path: Some("renamed.txt".into()),
        },
    );
    assert_eq!(
        event(&mut reader),
        DocumentEvent::Saved {
            buffer_id,
            sequence: 3,
            version: saved_version
        },
    );
    let DocumentEvent::Snapshot(renamed) = event(&mut reader) else {
        panic!("missing renamed document")
    };
    let path = server.root.join("renamed.txt");
    assert_eq!(renamed.path.as_deref(), path.to_str());
    assert_eq!(renamed.version, saved_version);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "written in the workspace"
    );
}

#[test]
fn concurrent_editors_share_document_versions_and_keep_separate_undo_groups() {
    use zess_protocol::document::DocumentOrigin;

    let server = Server::start("keep");
    let path = server.root.join("shared");
    fs::write(&path, "base").unwrap();
    let files = vec![path.to_string_lossy().into_owned()];
    let (mut first, mut first_reader, first_state, first_documents) =
        attach_with_documents(&server, "first", files.clone(), true);
    let (mut second, mut second_reader, second_state, second_documents) =
        attach_with_documents(&server, "second", files, true);
    let [initial] = first_documents.as_slice() else {
        panic!("expected the shared document");
    };
    assert_eq!(second_documents, first_documents);
    assert_ne!(first_state.focused_view, second_state.focused_view);
    let buffer_id = initial.buffer_id;
    let view_id = 7;
    let edit = |sequence, base_version, position, text: &str| DocumentRequest::Edit {
        buffer_id,
        sequence,
        base_version,
        origin: Some(DocumentOrigin {
            view_id,
            selection: DocumentSelection {
                ranges: vec![TextRange {
                    anchor: position,
                    head: position,
                }],
                primary: 0,
            },
        }),
        changes: vec![DocumentChange {
            start: position,
            end: position,
            insert: text.into(),
        }],
    };

    send(&mut first, edit(1, initial.version, 4, " A"));
    let DocumentEvent::Applied { version, .. } = event(&mut first_reader) else {
        panic!("expected first edit receipt");
    };
    let DocumentEvent::Snapshot(current) = event(&mut second_reader) else {
        panic!("expected publication to the second terminal");
    };
    assert_eq!(current.text, "base A");
    assert_eq!(current.version, version);
    assert_eq!(current.history.pending_view, None);

    send(&mut first, DocumentRequest::Read { buffer_id });
    let DocumentEvent::Snapshot(owned) = event(&mut first_reader) else {
        panic!("expected the active editor's snapshot");
    };
    assert_eq!(owned.history.pending_view, Some(view_id));

    send(&mut second, edit(1, initial.version, 4, " stale"));
    let DocumentEvent::Conflict { current, .. } = event(&mut second_reader) else {
        panic!("expected a stale-base conflict");
    };
    assert_eq!(current.text, "base A");
    assert_eq!(current.version, version);

    send(&mut second, edit(2, version, 6, " B"));
    let DocumentEvent::Applied { version, .. } = event(&mut second_reader) else {
        panic!("expected second edit receipt");
    };
    let DocumentEvent::Snapshot(edited) = event(&mut first_reader) else {
        panic!("expected publication to the first terminal");
    };
    assert_eq!(edited.text, "base A B");
    assert_eq!(edited.history.pending_view, None);

    send(
        &mut second,
        DocumentRequest::History {
            buffer_id,
            sequence: 3,
            base_version: version,
            action: DocumentHistoryAction::Undo,
        },
    );
    assert!(matches!(
        event(&mut second_reader),
        DocumentEvent::Applied { sequence: 3, .. }
    ));
    let DocumentEvent::Snapshot(undone) = event(&mut first_reader) else {
        panic!("expected the shared undo");
    };
    assert_eq!(undone.text, "base A");
}
