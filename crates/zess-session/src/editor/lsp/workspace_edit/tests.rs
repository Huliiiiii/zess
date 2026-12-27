use std::{
    fs,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use zess_protocol::document::{DocumentChange, DocumentHistoryAction};
use zess_protocol::{
    CodeActionSelection, CommandOutcome,
    ProjectHistoryDirection::{Redo, Undo},
    ProjectTransaction,
};

use super::*;
use crate::editor::tests::Fixture;

fn replace(start: u32, end: u32, text: &str) -> Value {
    json!({
        "range": {
            "start": {"line": 0, "character": start},
            "end": {"line": 0, "character": end}
        },
        "newText": text
    })
}

fn start(session: &Session, edit: Value) -> PendingEdit {
    PendingEdit::start(
        session,
        &WorkspaceSnapshot::capture(session),
        serde_json::from_value(edit).unwrap(),
        Encoding::Utf16,
        ServerInstance(1),
    )
    .unwrap()
}

fn finish(pending: PendingEdit, session: &mut Session) -> Result<()> {
    apply(
        pending,
        session,
        &mut PendingTransaction::new("Edit".into()),
    )
}

fn apply(
    mut pending: PendingEdit,
    session: &mut Session,
    tx: &mut PendingTransaction,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(result) = pending.try_apply(session, tx) {
            return result;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
}

fn insert(session: &mut Session, buffer: BufferId, text: &str) {
    session
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 0,
                end: 0,
                insert: text.into(),
            }],
            None,
        )
        .unwrap();
}

#[test]
fn edits_saved_and_unopened_documents_in_separate_undo_steps_without_saving() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "🦀abc");
    let second = fixture.write("second.txt", "xyz");
    let mut session = fixture.session(std::slice::from_ref(&first));
    let shared = session.load_file(&first).unwrap();
    let private = session.open_file_buffer(&first).unwrap();
    session
        .client_state
        .resources
        .fullscreen_documents
        .insert(private);

    let pending = start(
        &session,
        json!({
            "documentChanges": [
                {
                    "textDocument": {"uri": Url::from_file_path(&first).unwrap(), "version": null},
                    "edits": [replace(4, 5, "!"), replace(2, 2, "prefix "), replace(2, 3, "a1")]
                },
                {
                    "textDocument": {"uri": Url::from_file_path(&second).unwrap(), "version": null},
                    "edits": [replace(1, 2, "Y")]
                }
            ]
        }),
    );
    finish(pending, &mut session).unwrap();

    let opened = session
        .workspace_document_at(&session.document_path(&second))
        .unwrap();
    assert!(
        session
            .projected_client_workspace()
            .buffers
            .contains(&opened)
    );
    assert_eq!(session.document(private).unwrap().text(), "🦀abc");
    for (id, edited, original) in [(shared, "🦀prefix a1b!", "🦀abc"), (opened, "xYz", "xyz")] {
        let document = session.document(id).unwrap();
        assert_eq!(document.text(), edited);
        assert!(document.modified());
        session
            .change_document_history(id, &DocumentHistoryAction::Undo)
            .unwrap();
        assert_eq!(session.document(id).unwrap().text(), original);
    }
    assert_eq!(fs::read_to_string(first).unwrap(), "🦀abc");
    assert_eq!(fs::read_to_string(second).unwrap(), "xyz");
}

#[test]
fn stale_unversioned_changes_do_not_publish_any_document() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "abc");
    let second = fixture.write("second.txt", "xyz");
    let mut session = fixture.session(std::slice::from_ref(&first));
    let shared = session.load_file(&first).unwrap();
    let mut pending = start(
        &session,
        json!({
            "changes": {
                (Url::from_file_path(&first).unwrap().to_string()): [replace(0, 1, "A")],
                (Url::from_file_path(&second).unwrap().to_string()): [replace(0, 1, "X")]
            }
        }),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut tx = PendingTransaction::new("Edit".into());
    while matches!(pending.0, Stage::Resolving(..)) {
        assert!(pending.try_apply(&mut session, &mut tx).is_none());
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    insert(&mut session, shared, "later ");
    assert!(apply(pending, &mut session, &mut tx).is_err());
    assert_eq!(session.document(shared).unwrap().text(), "later abc");
    assert!(
        session
            .workspace_document_at(&session.document_path(&second))
            .is_none()
    );
}

fn check_preview_after_unpublished_write(
    disk: &str,
    expected_first: &str,
    expected_second: Option<&str>,
) {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "abc");
    let second = fixture.write("second.txt", "xyz");
    let mut session = fixture.session(std::slice::from_ref(&first));
    let shared = session.load_file(&first).unwrap();
    let second = session.document_path(&second);
    let mut observer = session.services.borrow_mut().observe_file(&second).unwrap();
    // OpenFile publishes an initial refresh when registration completes.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !observer.changed() {
        assert!(Instant::now() < deadline);
        session.services.borrow_mut().poll_changes().unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    observer.acknowledge();

    let mut preview = PendingPreview::new(start(
        &session,
        json!({
            "changes": {
                (Url::from_file_path(&first).unwrap().to_string()): [replace(0, 1, "A")],
                (Url::from_file_path(&second).unwrap().to_string()): [replace(0, 1, "X")]
            }
        }),
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    let (prepared, _) = loop {
        if let Some(result) = preview.try_prepare(&session) {
            break result.unwrap();
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    };
    // Keep both notifications within one unpublished refresh, regardless of wall time.
    let mut write_and_wait = |text: &str| {
        let before = observer.notification_count();
        fs::write(&second, text).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while observer.notification_count() == before {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!observer.changed());
    };
    write_and_wait("xyz");
    let pending = prepared.select(&session, CodeActionSelection::All).unwrap();
    let Stage::Revalidating(result_rx) = pending.0 else {
        panic!("confirmation should revalidate unopened targets");
    };

    // Hold the completed disk reads until the session observes a later write.
    let edits = result_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    write_and_wait(disk);
    let (edits_tx, edits_rx) = mpsc::channel();
    edits_tx.send(Ok(edits)).unwrap();
    let pending = PendingEdit(Stage::Revalidating(edits_rx));
    let result = finish(pending, &mut session);
    assert_eq!(result.is_ok(), expected_second.is_some(), "{result:?}");
    assert_eq!(session.document(shared).unwrap().text(), expected_first);
    let opened = session
        .workspace_document_at(&second)
        .map(|id| session.document(id).unwrap().text());
    assert_eq!(opened.as_deref(), expected_second);
    assert_eq!(fs::read_to_string(first).unwrap(), "abc");
    assert_eq!(fs::read_to_string(second).unwrap(), disk);
}

#[test]
fn a_disk_change_observed_after_revalidation_blocks_the_entire_preview() {
    check_preview_after_unpublished_write("own", "abc", None);
    check_preview_after_unpublished_write("xyz", "Abc", Some("Xyz"));
}

#[test]
fn invalid_edits_leave_earlier_documents_and_their_history_untouched() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "abc");
    let second = fixture.write("second.txt", "🦀xyz");
    let outside = Fixture::new();
    let external = outside.write("external.txt", "xyz");
    let mut session = fixture.session(std::slice::from_ref(&first));
    let shared = session.load_file(&first).unwrap();
    let uri = Url::from_file_path(&second).unwrap();
    let valid = json!({
        "textDocument": {"uri": Url::from_file_path(&first).unwrap(), "version": null},
        "edits": [replace(0, 1, "A")]
    });

    for invalid in [
        json!({"textDocument": {"uri": uri, "version": null}, "edits": [replace(1, 2, "!")]}),
        json!({"textDocument": {"uri": uri, "version": null}, "edits": [replace(2, 4, "!"), replace(3, 5, "?")]}),
        json!({"textDocument": {"uri": uri, "version": 9}, "edits": [replace(2, 3, "!")]}),
        json!({"textDocument": {"uri": Url::from_file_path(&external).unwrap(), "version": null}, "edits": [replace(0, 1, "!")]}),
        json!({"kind": "delete", "uri": uri}),
    ] {
        let pending = start(&session, json!({"documentChanges": [valid, invalid]}));
        assert!(finish(pending, &mut session).is_err(), "{invalid}");
        let document = session.document(shared).unwrap();
        assert_eq!(document.text(), "abc");
        assert!(!document.modified());
        assert_eq!(document.history_revision(), 0);
        assert!(
            session
                .workspace_document_at(&session.document_path(&second))
                .is_none()
        );
    }
    assert_eq!(fs::read_to_string(second).unwrap(), "🦀xyz");
}

#[test]
fn rejects_workspace_edits_that_require_confirmation() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "abc");
    let mut session = fixture.session(std::slice::from_ref(&first));
    let shared = session.load_file(&first).unwrap();
    let mut edit = replace(0, 1, "A");
    edit["annotationId"] = json!("confirm");

    let pending = start(
        &session,
        json!({
            "documentChanges": [{
                "textDocument": {"uri": Url::from_file_path(&first).unwrap(), "version": null},
                "edits": [edit]
            }],
            "changeAnnotations": {"confirm": {"label": "Rename", "needsConfirmation": true}}
        }),
    );
    assert!(finish(pending, &mut session).is_err());
    assert_eq!(session.document(shared).unwrap().text(), "abc");
}

#[test]
fn unsynchronized_edits_require_a_saved_document_matching_disk() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "abc");
    let config = fixture.write("config.txt", "abc");
    let mut session = fixture.session(&[first.clone(), config.clone()]);
    let first_id = session.load_file(&first).unwrap();
    let config_id = session.load_file(&config).unwrap();
    let first_uri = Url::from_file_path(&first).unwrap();
    let config_uri = Url::from_file_path(&config).unwrap();
    let edits = [
        json!({"changes": {
            (first_uri.as_str()): [replace(0, 1, "A")],
            (config_uri.as_str()): [replace(0, 1, "Z")]
        }}),
        json!({"documentChanges": [
            {"textDocument": {"uri": first_uri, "version": null}, "edits": [replace(0, 1, "A")]},
            {"textDocument": {"uri": config_uri, "version": null}, "edits": [replace(0, 1, "Z")]}
        ]}),
    ];

    fs::write(&config, "other").unwrap();
    let pending = start(&session, edits[0].clone());
    assert!(finish(pending, &mut session).is_err());
    assert_eq!(session.document(first_id).unwrap().text(), "abc");
    assert_eq!(session.document(config_id).unwrap().text(), "abc");

    fs::write(&config, "abc").unwrap();
    insert(&mut session, config_id, "X");
    let first_before = session.document_snapshot(first_id).unwrap();
    let config_before = session.document_snapshot(config_id).unwrap();
    assert_eq!(config_before.text, "Xabc");
    for edit in edits {
        let pending = start(&session, edit);
        assert!(finish(pending, &mut session).is_err());
        assert_eq!(session.document_snapshot(first_id).unwrap(), first_before);
        assert_eq!(session.document_snapshot(config_id).unwrap(), config_before);
    }
}

// Simulate the language server having received each open document's current version.
fn synchronized_edit(session: &Session, changes: &Value) -> PendingEdit {
    let mut snapshot = WorkspaceSnapshot::capture(session);
    let server = ServerInstance(1);
    for document in Arc::get_mut(&mut snapshot.documents).unwrap().values_mut() {
        document.servers.push(server);
    }
    PendingEdit::start(
        session,
        &snapshot,
        serde_json::from_value(json!({"changes": changes})).unwrap(),
        Encoding::Utf16,
        server,
    )
    .unwrap()
}

fn text_mut(session: &mut Session, buffer: BufferId) -> &mut TextBuffer {
    session.buffers.get_mut(&buffer).unwrap().text().unwrap()
}

fn assert_result(
    session: &Session,
    id: zess_protocol::ProjectTransactionId,
    transaction: &ProjectTransaction,
    first: (BufferId, bool, &str, &[std::ops::Range<usize>]),
    second: (BufferId, bool, &str, &[std::ops::Range<usize>]),
) {
    assert_eq!(transaction.id, id);
    assert_eq!(transaction.documents.len(), 2);
    for (buffer, modified_before_edit, contents, ranges) in [first, second] {
        let text = session.document(buffer).unwrap();
        let edit = transaction
            .documents
            .iter()
            .find(|edit| edit.buffer_id == buffer)
            .unwrap();
        assert_eq!(text.text(), contents);
        assert_eq!(edit.version, text.document_version());
        assert_eq!(edit.modified_before_edit, modified_before_edit);
        assert_eq!(edit.ranges, ranges);
    }
}

#[test]
fn project_history_preserves_typing_and_saved_state_across_multiple_batches() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "🦀abc");
    let second = fixture.write("second.txt", "xyz");
    let mut session = fixture.session(&[first.clone(), second.clone()]);
    let a = session.load_file(&first).unwrap();
    let b = session.load_file(&second).unwrap();
    insert(&mut session, a, "u");

    let first_uri = Url::from_file_path(&first).unwrap();
    let second_uri = Url::from_file_path(&second).unwrap();
    let mut tx = PendingTransaction::new("Rename".into());
    let pending = synchronized_edit(
        &session,
        &json!({
            (first_uri.as_str()): [replace(3, 4, "AA")],
            (second_uri.as_str()): [replace(1, 2, "")]
        }),
    );
    apply(pending, &mut session, &mut tx).unwrap();
    let pending = synchronized_edit(
        &session,
        &json!({
            (first_uri.as_str()): [replace(0, 0, "!")],
            (second_uri.as_str()): [replace(0, 0, "!")]
        }),
    );
    apply(pending, &mut session, &mut tx).unwrap();
    let CommandOutcome::ProjectEdited {
        transaction,
        error: Some(_),
    } = session.finish_project_transaction(tx, Err(anyhow::anyhow!("command failed")))
    else {
        panic!("a failed command must report all edits already applied")
    };
    assert_eq!(transaction.title, "Rename");
    let id = transaction.id;
    assert_result(
        &session,
        id,
        &transaction,
        (a, true, "!u🦀AAbc", &[0..1, 3..5]),
        (b, false, "!xz", &[0..1, 2..2]),
    );
    let state = session.document_snapshot(a).unwrap();
    assert_eq!(
        state
            .history
            .revisions
            .iter()
            .map(|r| r.project)
            .collect::<Vec<_>>(),
        [None, Some(id), Some(id)]
    );
    session.save_document(a, state.version, None).unwrap();

    let CommandOutcome::ProjectHistoryChanged {
        transaction,
        direction: Undo,
    } = session.apply_project_history(id, Undo).unwrap()
    else {
        panic!("expected undo")
    };
    assert_result(
        &session,
        id,
        &transaction,
        (a, true, "u🦀abc", &[0..0, 2..3]),
        (b, false, "xyz", &[0..0, 1..2]),
    );
    assert!(session.document(a).unwrap().modified());
    assert!(!session.document(b).unwrap().modified());
    assert_eq!(fs::read_to_string(&first).unwrap(), "!u🦀AAbc");
    let history = session.document_snapshot(a).unwrap().history;
    let mut replica = TextBuffer::new("u🦀abc");
    replica.restore_history(&history).unwrap();
    assert_eq!(replica.next_project_transaction(Undo), None);
    assert_eq!(replica.next_project_transaction(Redo), Some(id));

    let CommandOutcome::ProjectHistoryChanged {
        transaction,
        direction: Redo,
    } = session.apply_project_history(id, Redo).unwrap()
    else {
        panic!("expected redo")
    };
    assert_result(
        &session,
        id,
        &transaction,
        (a, true, "!u🦀AAbc", &[0..1, 3..5]),
        (b, false, "!xz", &[0..1, 2..2]),
    );
    assert!(!session.document(a).unwrap().modified());
    assert!(session.document(b).unwrap().modified());
}

#[test]
fn project_history_rejects_conflicting_edits_and_forks_before_touching_any_buffer() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "abc");
    let second = fixture.write("second.txt", "xyz");
    let mut session = fixture.session(&[first.clone(), second.clone()]);
    let a = session.load_file(&first).unwrap();
    let b = session.load_file(&second).unwrap();
    let first_uri = Url::from_file_path(&first).unwrap();
    let mut tx = PendingTransaction::new("Rename".into());
    let pending = synchronized_edit(
        &session,
        &json!({
            (first_uri.as_str()): [replace(0, 1, "A")],
            (Url::from_file_path(&second).unwrap().as_str()): [replace(0, 1, "X")]
        }),
    );
    apply(pending, &mut session, &mut tx).unwrap();
    let first_edited = session.document_snapshot(a).unwrap();
    insert(&mut session, b, "later ");
    let pending = synchronized_edit(
        &session,
        &json!({(first_uri.as_str()): [replace(1, 2, "B")]}),
    );
    let result = apply(pending, &mut session, &mut tx);
    assert!(result.is_err());
    let CommandOutcome::ProjectEdited {
        transaction,
        error: Some(_),
    } = session.finish_project_transaction(tx, result)
    else {
        panic!("the first batch must be recoverable")
    };
    let id = transaction.id;
    assert_eq!(
        transaction
            .documents
            .iter()
            .find(|d| d.buffer_id == b)
            .unwrap()
            .ranges,
        std::slice::from_ref(&(6..7))
    );
    assert!(session.apply_project_history(id, Undo).is_err());
    text_mut(&mut session, b).finish_document_edit();
    assert!(session.apply_project_history(id, Undo).is_err());
    assert_eq!(session.document_snapshot(a).unwrap(), first_edited);
    assert_eq!(session.document(b).unwrap().text(), "later Xyz");

    session
        .change_document_history(b, &DocumentHistoryAction::Undo)
        .unwrap();
    text_mut(&mut session, b).set_readonly(true);
    assert!(session.apply_project_history(id, Undo).is_err());
    assert_eq!(session.document_snapshot(a).unwrap(), first_edited);
    text_mut(&mut session, b).set_readonly(false);
    session.apply_project_history(id, Undo).unwrap();
    let first_undone = session.document_snapshot(a).unwrap();
    insert(&mut session, b, "fork ");
    session
        .change_document_history(b, &DocumentHistoryAction::Undo)
        .unwrap();
    assert!(session.apply_project_history(id, Redo).is_err());
    assert_eq!(session.document_snapshot(a).unwrap(), first_undone);
    assert_eq!(session.document(b).unwrap().text(), "xyz");
    assert_eq!(
        text_mut(&mut session, b).next_project_transaction(Redo),
        None
    );
}

#[test]
fn replacing_history_invalidates_project_revisions_even_with_identical_indices_and_markers() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "abc");
    let mut session = fixture.session(std::slice::from_ref(&first));
    let buffer = session.load_file(&first).unwrap();
    let mut tx = PendingTransaction::new("Rename".into());
    let pending = synchronized_edit(
        &session,
        &json!({
            (Url::from_file_path(&first).unwrap().as_str()): [replace(0, 1, "A")]
        }),
    );
    apply(pending, &mut session, &mut tx).unwrap();
    let CommandOutcome::ProjectEdited { transaction, .. } =
        session.finish_project_transaction(tx, Ok(()))
    else {
        panic!("expected a project edit")
    };
    let edited = session.document_snapshot(buffer).unwrap();
    text_mut(&mut session, buffer)
        .restore_history(&edited.history)
        .unwrap();
    assert!(session.apply_project_history(transaction.id, Undo).is_err());
    assert_eq!(session.document_snapshot(buffer).unwrap(), edited);
}

#[test]
fn later_batches_keep_the_original_revision_of_files_edited_by_another_client() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "abc");
    let second = fixture.write("second.txt", "xyz");
    let third = fixture.write("third.txt", "123");
    let mut session = fixture.session(&[first.clone(), second.clone()]);
    let a = session.load_file(&first).unwrap();
    let b = session.load_file(&second).unwrap();
    let mut snapshot = WorkspaceSnapshot::capture(&session);
    let mut tx = PendingTransaction::new("Rename".into());
    let pending = PendingEdit::start(
        &session,
        &snapshot,
        serde_json::from_value(json!({"changes": {
            (Url::from_file_path(&first).unwrap().as_str()): [replace(0, 1, "A")],
            (Url::from_file_path(&third).unwrap().as_str()): [replace(0, 1, "one")]
        }}))
        .unwrap(),
        Encoding::Utf16,
        ServerInstance(1),
    )
    .unwrap();

    // Saving the concurrent edit makes the new contents eligible for an
    // unversioned edit if the original snapshot is accidentally replaced.
    insert(&mut session, b, "later ");
    let version = session.document(b).unwrap().document_version();
    session.save_document(b, version, None).unwrap();
    let saved = session.document_snapshot(b).unwrap();
    apply(pending, &mut session, &mut tx).unwrap();
    snapshot.advance(&session, &tx);
    let c = session
        .workspace_document_at(&session.document_path(&third))
        .unwrap();
    for buffer in [a, c] {
        let text = session.document(buffer).unwrap();
        let captured = &snapshot.documents[text.path().unwrap()];
        assert_eq!(captured.buffer, buffer);
        assert_eq!(captured.version, text.document_version());
    }

    let pending = PendingEdit::start(
        &session,
        &snapshot,
        serde_json::from_value(json!({"changes": {
            (Url::from_file_path(&second).unwrap().as_str()): [replace(0, 1, "X")]
        }}))
        .unwrap(),
        Encoding::Utf16,
        ServerInstance(1),
    )
    .unwrap();
    assert!(apply(pending, &mut session, &mut tx).is_err());
    assert_eq!(session.document_snapshot(b).unwrap(), saved);
}

#[test]
fn cancelling_adjacent_edits_create_no_revision_and_leave_only_changed_ranges() {
    let fixture = Fixture::new();
    let first = fixture.write("first.txt", "abc");
    let second = fixture.write("second.txt", "abc");
    let mut session = fixture.session(&[first.clone(), second.clone()]);
    let a = session.load_file(&first).unwrap();
    let b = session.load_file(&second).unwrap();
    let original = session.document_snapshot(a).unwrap();
    let mut tx = PendingTransaction::new("Rename".into());
    let pending = start(
        &session,
        json!({"changes": {
            (Url::from_file_path(&first).unwrap().as_str()): [
                replace(0, 1, "ab"), replace(1, 2, "")
            ],
            (Url::from_file_path(&second).unwrap().as_str()): [
                replace(0, 1, "ab"), replace(1, 2, ""), replace(3, 3, "一"), replace(3, 3, "二")
            ]
        }}),
    );
    apply(pending, &mut session, &mut tx).unwrap();
    let CommandOutcome::ProjectEdited {
        transaction,
        error: None,
    } = session.finish_project_transaction(tx, Ok(()))
    else {
        panic!("only the final insertion should remain")
    };
    assert_eq!(session.document_snapshot(a).unwrap(), original);
    assert_eq!(session.document(b).unwrap().text(), "abc一二");
    let [edit] = transaction.documents.as_slice() else {
        panic!("only the second file changed")
    };
    assert_eq!(edit.buffer_id, b);
    assert_eq!(edit.ranges, std::slice::from_ref(&(3..5)));
}

#[test]
fn shifting_identical_spaces_does_not_modify_the_document_or_record_an_edit() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "  x");
    let mut session = fixture.session(std::slice::from_ref(&path));
    let buffer = session.load_file(&path).unwrap();
    let before = session.document_snapshot(buffer).unwrap();
    let mut tx = PendingTransaction::new("Format".into());
    let pending = start(
        &session,
        json!({"changes": {
            (Url::from_file_path(&path).unwrap().as_str()): [
                replace(0, 1, ""), replace(2, 2, " ")
            ]
        }}),
    );
    apply(pending, &mut session, &mut tx).unwrap();
    assert!(matches!(
        session.finish_project_transaction(tx, Ok(())),
        CommandOutcome::Applied
    ));
    assert_eq!(session.document_snapshot(buffer).unwrap(), before);
}
