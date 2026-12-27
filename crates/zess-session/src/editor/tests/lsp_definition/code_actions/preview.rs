use super::*;
use zess_protocol::{
    CodeActionChangeId, CodeActionPreview, CodeActionPreviewId, CodeActionSelection,
};

fn preview(
    fixture: &Fixture,
    session: &mut Session,
    menu: CodeActionMenuId,
    index: usize,
    id: CodeActionPreviewId,
) -> std::result::Result<CodeActionPreview, zess_error::ErrorReport> {
    session.preview_code_action(menu, index, id);
    let mut response = None;
    wait_for_server(fixture, session, |session| {
        for message in session.take_language_server_messages() {
            if let ServerMessage::CodeActionPreview {
                menu: received,
                preview,
                result,
            } = message
            {
                assert_eq!((received, preview), (menu, id));
                assert!(response.replace(result).is_none());
            }
        }
        response.is_some()
    });
    response.unwrap()
}

fn whole_file_rewrite_session(fixture: &Fixture, draft: &str) -> (Session, u64) {
    let (mut session, buffer) = fixer_session(
        fixture,
        r#"
doc = open_document(codeActionProvider=True)
changed = expect("textDocument/didChange")
assert changed["params"]["contentChanges"] == [{"text": "🦀draft\r\nremove\r\nkeep\r\ntail"}]

def replace(line, column, text):
    span = {"start": {"line": 0, "character": 0}, "end": {"line": line, "character": column}}
    return [{"range": span, "newText": text}]

changes = {
    doc["uri"]: replace(3, 4, "🦀draft\r\nkeep\r\nend"),
    Path("other.txt").absolute().as_uri(): replace(0, 3, "new"),
    Path("skip.txt").absolute().as_uri(): replace(0, 3, "skipped"),
}
respond(expect("textDocument/codeAction"), [{"title": "Rewrite", "edit": {"changes": changes}}])
changed = expect("textDocument/didChange")
assert changed["params"]["contentChanges"] == [{"text": "🦀draft\r\nkeep\r\ntail"}]
Path("synced").touch()
"#,
    );
    session
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 0,
                end: 5,
                insert: draft.into(),
            }],
            None,
        )
        .unwrap();
    (session, buffer)
}

#[test]
fn selected_changes_from_whole_file_edits_undo_together_to_the_unsaved_text() {
    let fixture = Fixture::new();
    let other = fixture.write("other.txt", "old");
    let skipped = fixture.write("skip.txt", "old");
    let draft = "🦀draft\r\nremove\r\nkeep\r\ntail";
    let (mut session, buffer) = whole_file_rewrite_session(&fixture, draft);
    let version = session.document(buffer).unwrap().document_version();
    let (menu, _) = actions(&fixture, &mut session, buffer);
    let cancelled = CodeActionPreviewId(1);
    preview(&fixture, &mut session, menu, 0, cancelled).unwrap();
    session.cancel_code_action_preview(menu, cancelled);
    let stale = CommandAction::ApplyCodeActionPreview {
        menu,
        preview: cancelled,
        selection: CodeActionSelection::All,
    };
    assert!(matches!(
        complete(&fixture, &mut session, "cancelled", &stale),
        CommandOutcome::Failed { .. }
    ));

    let id = CodeActionPreviewId(2);
    let result = preview(&fixture, &mut session, menu, 0, id).unwrap();
    assert_eq!(result.command, None);
    let [main, other_file, skipped_file] = &result.files[..] else {
        panic!("expected three preview files, got {result:?}");
    };
    assert_eq!(main.path, "main.rs");
    assert!(main.modified_before_edit);
    let [delete, replace] = &main.changes[..] else {
        panic!("expected two independent changes, got {main:?}");
    };
    assert_eq!((delete.original_line, delete.modified_line), (1, 1));
    assert_eq!(delete.context_before, "🦀draft\r\n");
    assert_eq!(delete.removed, "remove\r\n");
    assert_eq!(delete.added, "");
    assert_eq!(delete.context_after, "keep\r\n");
    assert_eq!((replace.original_line, replace.modified_line), (3, 2));
    assert_eq!(replace.removed, "tail");
    assert_eq!(replace.added, "end");
    assert_eq!(other_file.path, "other.txt");
    assert!(!other_file.modified_before_edit);
    assert_eq!(skipped_file.path, "skip.txt");
    assert_eq!(
        session.document(buffer).unwrap().document_version(),
        version
    );
    assert_eq!(session.document(buffer).unwrap().text(), draft);
    assert_eq!(session.workspace_document_at(&other), None);
    assert_eq!(session.workspace_document_at(&skipped), None);

    let apply = CommandAction::ApplyCodeActionPreview {
        menu,
        preview: id,
        selection: CodeActionSelection::Selected(vec![other_file.changes[0].id, delete.id]),
    };
    let outcome = complete(&fixture, &mut session, "rewrite", &apply);
    let CommandOutcome::ProjectEdited {
        transaction,
        error: None,
    } = outcome
    else {
        panic!("expected one successful project edit, got {outcome:?}");
    };
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("synced").exists()
    });
    assert_eq!(transaction.documents.len(), 2);
    assert_eq!(
        session.document(buffer).unwrap().text(),
        "🦀draft\r\nkeep\r\ntail"
    );
    let other_id = session.workspace_document_at(&other).unwrap();
    assert_eq!(session.document(other_id).unwrap().text(), "new");
    assert_eq!(session.workspace_document_at(&skipped), None);
    assert_eq!(fs::read_to_string(&skipped).unwrap(), "old");
    assert_eq!(fs::read_to_string(&other).unwrap(), "old");
    assert_eq!(
        fs::read_to_string(fixture.0.join("main.rs")).unwrap(),
        "🦀foo\n"
    );

    let undo = CommandAction::ProjectHistory {
        transaction: transaction.id,
        direction: ProjectHistoryDirection::Undo,
    };
    assert!(matches!(
        complete(&fixture, &mut session, "undo", &undo),
        CommandOutcome::ProjectHistoryChanged {
            direction: ProjectHistoryDirection::Undo,
            ..
        }
    ));
    assert_eq!(session.document(buffer).unwrap().text(), draft);
    assert!(session.document(buffer).unwrap().modified());
    assert_eq!(session.document(other_id).unwrap().text(), "old");
    assert!(!session.document(other_id).unwrap().modified());
}

fn workspace_session(fixture: &Fixture, other_text: &str) -> (Session, u64, u64) {
    fixture.write("unopened.txt", "old");
    let (mut session, buffer) = fixer_session(
        fixture,
        r#"
doc = open_document(codeActionProvider=True, executeCommandProvider={"commands": ["finish"]})
other = expect("textDocument/didOpen")["params"]["textDocument"]
request = expect("textDocument/codeAction")
span = {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}
changes = {
    doc["uri"]: [{"range": request["params"]["range"], "newText": "bar"}],
    other["uri"]: [{"range": span, "newText": "new"}],
    Path("unopened.txt").absolute().as_uri(): [{"range": span, "newText": "new"}],
}
action = {"title": "Change all", "edit": {"changes": changes}}
if other["text"] == "new":
    action["command"] = {"title": "Finish", "command": "finish"}
respond(request, [action])
if "command" in action:
    change = expect("textDocument/didChange")["params"]
    assert change["textDocument"]["uri"] == other["uri"] and change["contentChanges"] == [{"text": "own"}]
    respond(expect("textDocument/codeAction"), [])
"#,
    );
    let other = session
        .load_file(&fixture.write("other.rs", other_text))
        .unwrap();
    session.select_client("owner", Some(buffer));
    (session, buffer, other)
}

#[test]
fn applying_all_rechecks_even_targets_with_no_visible_change_before_running_a_command() {
    let fixture = Fixture::new();
    let (mut session, buffer, other) = workspace_session(&fixture, "new");
    let (menu, _) = actions(&fixture, &mut session, buffer);
    let id = CodeActionPreviewId(1);
    let result = preview(&fixture, &mut session, menu, 0, id).unwrap();
    assert_eq!(result.command.as_deref(), Some("finish"));
    let paths: Vec<_> = result.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(paths, ["main.rs", "unopened.txt"]);

    session.select_client("other", Some(other));
    session
        .edit_document(
            other,
            &[DocumentChange {
                start: 0,
                end: 3,
                insert: "own".into(),
            }],
            None,
        )
        .unwrap();
    session.select_client("owner", Some(buffer));

    let apply = CommandAction::ApplyCodeActionPreview {
        menu,
        preview: id,
        selection: CodeActionSelection::All,
    };
    assert!(matches!(
        complete(&fixture, &mut session, "stale", &apply),
        CommandOutcome::Failed { .. }
    ));
    // The server must receive the next query without an intervening executeCommand.
    assert!(actions(&fixture, &mut session, buffer).1.is_empty());
    assert_eq!(session.document(buffer).unwrap().text(), "🦀foo\n");
    assert_eq!(session.document(other).unwrap().text(), "own");
    assert_eq!(
        session.workspace_document_at(&fixture.0.join("unopened.txt")),
        None
    );
}

#[test]
fn a_disk_change_to_an_unopened_target_invalidates_the_whole_preview() {
    let fixture = Fixture::new();
    let (mut session, buffer, other) = workspace_session(&fixture, "old");
    let (menu, _) = actions(&fixture, &mut session, buffer);
    let id = CodeActionPreviewId(1);
    preview(&fixture, &mut session, menu, 0, id).unwrap();

    let unopened = fixture.write("unopened.txt", "own");
    let apply = CommandAction::ApplyCodeActionPreview {
        menu,
        preview: id,
        selection: CodeActionSelection::All,
    };
    assert!(matches!(
        complete(&fixture, &mut session, "stale", &apply),
        CommandOutcome::Failed { .. }
    ));
    assert_eq!(session.document(buffer).unwrap().text(), "🦀foo\n");
    assert_eq!(session.document(other).unwrap().text(), "old");
    assert_eq!(session.workspace_document_at(&unopened), None);
    assert_eq!(fs::read_to_string(&unopened).unwrap(), "own");
}

#[test]
fn an_unknown_change_id_rejects_the_valid_part_of_the_selection_too() {
    let fixture = Fixture::new();
    let (mut session, buffer, other) = workspace_session(&fixture, "old");
    let (menu, _) = actions(&fixture, &mut session, buffer);
    let id = CodeActionPreviewId(1);
    let result = preview(&fixture, &mut session, menu, 0, id).unwrap();
    let known = result.files[0].changes[0].id;
    let apply = CommandAction::ApplyCodeActionPreview {
        menu,
        preview: id,
        selection: CodeActionSelection::Selected(vec![known, CodeActionChangeId(100)]),
    };
    assert!(matches!(
        complete(&fixture, &mut session, "invalid", &apply),
        CommandOutcome::Failed { .. }
    ));
    assert_eq!(session.document(buffer).unwrap().text(), "🦀foo\n");
    assert_eq!(session.document(other).unwrap().text(), "old");
    assert_eq!(
        session.workspace_document_at(&fixture.0.join("unopened.txt")),
        None
    );
}

#[test]
fn a_resolved_command_requires_full_confirmation_and_runs_after_the_edit_syncs() {
    let fixture = Fixture::new();
    let other = fixture.write("other.txt", "old");
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
doc = open_document(codeActionProvider={"resolveProvider": True},
                    executeCommandProvider={"commands": ["finish"]})
command = {"title": "Finish", "command": "finish", "arguments": [17]}
action = {"title": "Fix", "data": 17}
for attempt in range(2):
    request = expect("textDocument/codeAction")
    respond(request, [command, action])
    resolve = expect("codeAction/resolve")
    assert resolve["params"]["data"] == 17
    span = {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}
    changes = {
        doc["uri"]: [{"range": request["params"]["range"], "newText": "bar"}],
        Path("other.txt").absolute().as_uri(): [{"range": span, "newText": "new"}],
    }
    respond(resolve, {**action, "edit": {"changes": changes}, "command": command})

respond(expect("textDocument/codeAction"), [])
changed = expect("textDocument/didChange")
assert changed["params"]["contentChanges"] == [{"text": "🦀bar\n"}]
run = expect("workspace/executeCommand")
assert run["params"]["command"] == "finish" and run["params"]["arguments"] == [17]
Path("executed").touch()
respond(run, None)
"#,
    );
    session.select_client("owner", Some(buffer));
    let (menu, _) = actions(&fixture, &mut session, buffer);
    assert!(preview(&fixture, &mut session, menu, 0, CodeActionPreviewId(1)).is_err());
    let id = CodeActionPreviewId(2);
    let result = preview(&fixture, &mut session, menu, 1, id).unwrap();
    assert_eq!(result.command.as_deref(), Some("finish"));
    assert_eq!(result.files.len(), 2);
    let partial = CommandAction::ApplyCodeActionPreview {
        menu,
        preview: id,
        selection: CodeActionSelection::Selected(vec![result.files[0].changes[0].id]),
    };
    assert!(matches!(
        complete(&fixture, &mut session, "partial", &partial),
        CommandOutcome::Failed { .. }
    ));
    assert_eq!(session.document(buffer).unwrap().text(), "🦀foo\n");
    assert_eq!(session.workspace_document_at(&other), None);

    let (menu, _) = actions(&fixture, &mut session, buffer);
    let id = CodeActionPreviewId(3);
    preview(&fixture, &mut session, menu, 1, id).unwrap();

    // The server must see this query before any didChange or executeCommand.
    session.select_client("probe", Some(buffer));
    assert!(actions(&fixture, &mut session, buffer).1.is_empty());
    session.select_client("owner", Some(buffer));

    let all = CommandAction::ApplyCodeActionPreview {
        menu,
        preview: id,
        selection: CodeActionSelection::All,
    };
    assert!(matches!(
        complete(&fixture, &mut session, "all", &all),
        CommandOutcome::ProjectEdited { transaction, error: None } if transaction.title == "Fix"
    ));
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("executed").exists()
    });
    assert_eq!(session.document(buffer).unwrap().text(), "🦀bar\n");
    let other = session.workspace_document_at(&other).unwrap();
    assert_eq!(session.document(other).unwrap().text(), "new");
}
