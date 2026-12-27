mod preview;

use super::*;
use zess_protocol::{
    CodeActionItem, CodeActionMenuId, CodeActionRequest, CodeActionRequestId,
    ProjectHistoryDirection, ServerMessage, TextRange,
};

fn complete(
    fixture: &Fixture,
    session: &mut Session,
    id: &str,
    action: &CommandAction,
) -> CommandOutcome {
    if let Some(outcome) = session.begin_operation(id, action) {
        return outcome;
    }
    wait_for_completion(fixture, session, id)
}

fn wait_for_completion(fixture: &Fixture, session: &mut Session, id: &str) -> CommandOutcome {
    wait_for_server(fixture, session, |session| {
        !session.client_state.operation_completions.is_empty()
    });
    let mut results = session.take_operation_completions();
    assert_eq!(results.len(), 1);
    let (operation, outcome) = results.pop().unwrap();
    assert_eq!(operation, id);
    outcome
}

fn request_actions(session: &mut Session, buffer: u64, id: u64) {
    session.request_code_actions(&CodeActionRequest {
        id: CodeActionRequestId(id),
        buffer_id: buffer,
        version: session.document(buffer).unwrap().document_version(),
        range: TextRange { anchor: 4, head: 1 },
    });
}

fn actions(
    fixture: &Fixture,
    session: &mut Session,
    buffer: u64,
) -> (CodeActionMenuId, Vec<CodeActionItem>) {
    request_actions(session, buffer, 42);
    let mut menu = None;
    wait_for_server(fixture, session, |session| {
        for message in session.take_language_server_messages() {
            if let ServerMessage::CodeActions { id, result } = message {
                assert_eq!(id, CodeActionRequestId(42));
                assert!(menu.replace(result.unwrap()).is_none());
            }
        }
        menu.is_some()
    });
    let menu = menu.unwrap();
    (menu.menu, menu.items)
}

const RESOLVE_AND_EXECUTE: &str = r#"
doc = open_document(positionEncoding="utf-8", codeActionProvider={"resolveProvider": True},
                    executeCommandProvider={"commands": ["finish"]})
uri = doc["uri"]
span = {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 7}}

def edit(text):
    return {"changes": {uri: [{"range": span, "newText": text}]}}

server = sys.argv[1]
diagnostic = {"message": "unknown name", "range": span, "data": {"server": server}}
outside = {"message": "another line", "range": {
    "start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1},
}}
if server == "linter":
    diagnostic["range"] = {**span, "end": {"line": 0, "character": 6}}
send({"method": "textDocument/publishDiagnostics", "params": {
    "uri": uri, "version": doc["version"], "diagnostics": [outside, diagnostic],
}})
request = expect("textDocument/codeAction")
params = request["params"]
assert params["textDocument"]["uri"] == uri
assert params["range"] == span, params
assert params["context"] == {"diagnostics": [diagnostic]}, params

if server == "linter":
    respond(request, [{"title": "Alternative", "command": "finish"}])
else:
    preferred = {"title": "Fix name", "kind": "quickfix.fixer.name", "isPreferred": True, "data": {"fix": [17, 2]}}
    respond(request, [
        {"title": "Other", "command": "finish"},
        {"title": "Unavailable", "disabled": {"reason": "unavailable"}},
        preferred,
    ])
    resolve = expect("codeAction/resolve")
    assert resolve["params"]["data"] == preferred["data"]
    respond(resolve, {**preferred, "edit": edit("bar"),
                      "command": {"title": "Finish", "command": "finish", "arguments": [17]}})
    changed = expect("textDocument/didChange")["params"]
    assert changed["textDocument"]["uri"] == uri
    assert changed["contentChanges"] == [{"text": "🦀bar\nx\n"}], changed
    command = expect("workspace/executeCommand")
    assert command["params"]["command"] == "finish"
    assert command["params"]["arguments"] == [17]
    def apply_edit(request_id, text, expected):
        send({"id": request_id, "method": "workspace/applyEdit", "params": {"edit": edit(text)}})
        reply = receive()
        if reply.get("method") == "textDocument/didChange":
            reply = receive()
        assert reply["id"] == request_id and reply["result"]["applied"] is expected, reply

    apply_edit(10, "baz", True)
    respond(command, None)
    apply_edit(11, "bad", False)
    Path("denied").touch()
"#;

#[test]
fn preferred_action_syncs_its_edit_before_granting_the_command_permission_to_edit() {
    let fixture = Fixture::new();
    let (mut session, buffer) = language_server_session(
        &fixture,
        "🦀foo\nx\n",
        r#""linter" "fixer" "fixer""#,
        RESOLVE_AND_EXECUTE,
    );
    wait_for_server(&fixture, &mut session, |session| {
        session.snapshot().buffers.iter().any(|summary| {
            summary.id == buffer
                && summary.lsp.code_action
                && summary
                    .diagnostics
                    .as_ref()
                    .is_some_and(|diagnostics| diagnostics.ranges.len() == 3)
        })
    });

    let (menu, items) = actions(&fixture, &mut session, buffer);
    assert_eq!(
        items,
        [
            CodeActionItem {
                title: "Fix name".into(),
                kind: Some("quickfix.fixer.name".into()),
                server: "fixer".into(),
                preferred: true
            },
            CodeActionItem {
                title: "Alternative".into(),
                kind: None,
                server: "linter".into(),
                preferred: false
            },
            CodeActionItem {
                title: "Other".into(),
                kind: None,
                server: "fixer".into(),
                preferred: false
            },
        ]
    );

    let apply = CommandAction::ApplyCodeAction { menu, index: 0 };
    assert!(matches!(
        complete(&fixture, &mut session, "apply", &apply),
        CommandOutcome::ProjectEdited { transaction, error: None } if transaction.title == "Fix name"
    ));
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("denied").exists()
    });
    assert_eq!(session.document(buffer).unwrap().text(), "🦀baz\nx\n");
    assert_eq!(
        fs::read_to_string(fixture.0.join("main.rs")).unwrap(),
        "🦀foo\nx\n"
    );
}

#[test]
fn code_actions_cannot_be_applied_by_another_client_or_after_an_edit() {
    let fixture = Fixture::new();
    let (mut session, buffer) = language_server_session(
        &fixture,
        "🦀foo\n",
        r#"(options (name "fixer") (only-features (array "code-action")))"#,
        r#"
doc = open_document(codeActionProvider=True)
request = expect("textDocument/codeAction")
respond(request, [{"title": "Replace", "edit": {"changes": {doc["uri"]: [
    {"range": request["params"]["range"], "newText": "bar"},
]}}}])
"#,
    );
    session.select_client("owner", Some(buffer));
    wait_for_server(&fixture, &mut session, |session| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|summary| summary.id == buffer && summary.lsp.code_action)
    });
    let (menu, _) = actions(&fixture, &mut session, buffer);
    let apply = CommandAction::ApplyCodeAction { menu, index: 0 };

    session.select_client("other", Some(buffer));
    assert!(matches!(
        complete(&fixture, &mut session, "foreign", &apply),
        CommandOutcome::Failed { .. }
    ));
    session
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 4,
                end: 4,
                insert: " ".into(),
            }],
            None,
        )
        .unwrap();
    session.select_client("owner", Some(buffer));
    assert!(matches!(
        complete(&fixture, &mut session, "stale", &apply),
        CommandOutcome::Failed { .. }
    ));
    assert_eq!(session.document(buffer).unwrap().text(), "🦀foo \n");
}

#[test]
fn unsupported_command_rejects_the_action_before_its_edit_is_applied() {
    let fixture = Fixture::new();
    let (mut session, buffer) = language_server_session(
        &fixture,
        "🦀foo\n",
        r#""fixer""#,
        r#"
doc = open_document(codeActionProvider=True, executeCommandProvider={"commands": ["other"]})
request = expect("textDocument/codeAction")
respond(request, [{"title": "Fix", "edit": {"changes": {doc["uri"]: [
    {"range": request["params"]["range"], "newText": "bar"},
]}}, "command": {"title": "Finish", "command": "finish"}}])
"#,
    );
    wait_for_server(&fixture, &mut session, |session| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|summary| summary.id == buffer && summary.lsp.code_action)
    });
    let (menu, items) = actions(&fixture, &mut session, buffer);
    assert_eq!(items.len(), 1);
    let apply = CommandAction::ApplyCodeAction { menu, index: 0 };
    assert!(matches!(
        complete(&fixture, &mut session, "unsupported", &apply),
        CommandOutcome::Failed { .. }
    ));
    let document = session.document(buffer).unwrap();
    assert_eq!(document.text(), "🦀foo\n");
    assert!(!document.modified());
}

fn fixer_session(fixture: &Fixture, scenario: &str) -> (Session, u64) {
    let (mut session, buffer) = language_server_session(fixture, "🦀foo\n", r#""fixer""#, scenario);
    wait_for_server(fixture, &mut session, |session| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|summary| summary.id == buffer && summary.lsp.code_action)
    });
    (session, buffer)
}

fn select_action(
    fixture: &Fixture,
    session: &mut Session,
    buffer: u64,
    title: &str,
) -> CommandAction {
    let (menu, items) = actions(fixture, session, buffer);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, title);
    CommandAction::ApplyCodeAction { menu, index: 0 }
}

#[test]
fn dismissal_only_closes_the_matching_menu_for_the_current_client_before_submission() {
    let fixture = Fixture::new();
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
open_document(codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
for title in ["Dismissed", "Current"]:
    respond(expect("textDocument/codeAction"), [{"title": title, "command": "run", "arguments": [title]}])
run = expect("workspace/executeCommand")
assert run["params"]["arguments"] == ["Current"], run
respond(run, None)
"#,
    );
    session.select_client("owner", Some(buffer));
    let (dismissed, items) = actions(&fixture, &mut session, buffer);
    assert_eq!(items[0].title, "Dismissed");
    session.dismiss_code_actions(dismissed);
    let stale = CommandAction::ApplyCodeAction {
        menu: dismissed,
        index: 0,
    };
    assert!(matches!(
        complete(&fixture, &mut session, "dismissed", &stale),
        CommandOutcome::Failed { .. }
    ));

    let (menu, _) = actions(&fixture, &mut session, buffer);
    session.dismiss_code_actions(dismissed);
    session.select_client("other", Some(buffer));
    session.dismiss_code_actions(menu);
    session.select_client("owner", Some(buffer));

    let current = CommandAction::ApplyCodeAction { menu, index: 0 };
    assert_eq!(session.begin_operation("current", &current), None);
    session.dismiss_code_actions(menu);
    assert_eq!(
        wait_for_completion(&fixture, &mut session, "current"),
        CommandOutcome::Applied
    );
}

#[test]
fn cancelling_a_command_rejects_queued_and_late_edits_until_the_server_replies() {
    cancel_during_edit(false);
    cancel_during_edit(true);
}

fn cancel_during_edit(start_preparation: bool) {
    let fixture = Fixture::new();
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
doc = open_document(codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
first = expect("textDocument/codeAction")
respond(first, [{"title": "First", "command": "run"}])
running = expect("workspace/executeCommand")
edit = {"changes": {doc["uri"]: [{"range": first["params"]["range"], "newText": "bad"}]}}
send({"id": 20, "method": "workspace/applyEdit", "params": {"edit": edit}})
next_action = [{"title": "Next", "command": "run"}]
respond(expect("textDocument/codeAction"), next_action)
reply = receive()
assert reply.get("id") == 20 and reply["result"]["applied"] is False, reply
cancel = expect("$/cancelRequest")
assert cancel["params"]["id"] == running["id"]

retry = expect("textDocument/codeAction")
send({"id": 21, "method": "workspace/applyEdit", "params": {"edit": edit}})
reply = receive()
assert reply["id"] == 21 and reply["result"]["applied"] is False, reply
respond(running, None)
respond(retry, next_action)
respond(expect("workspace/executeCommand"), None)
"#,
    );
    session.select_client("first", Some(buffer));
    let first = select_action(&fixture, &mut session, buffer, "First");
    assert_eq!(session.begin_operation("first", &first), None);

    // The server sends applyEdit before replying to the second client. Polling
    // that client queues the edit without starting the first client's transaction.
    session.select_client("second", Some(buffer));
    let next = select_action(&fixture, &mut session, buffer, "Next");
    session.select_client("first", Some(buffer));
    if start_preparation {
        // One tick starts preparation. The next would commit the edit.
        session.tick();
    }
    session.detach_language_requests();
    assert!(matches!(
        session.take_operation_completions().as_slice(),
        [(id, CommandOutcome::Failed { .. })] if id == "first"
    ));

    session.select_client("second", Some(buffer));
    assert!(matches!(
        complete(&fixture, &mut session, "blocked", &next),
        CommandOutcome::Failed { .. }
    ));

    let retry = select_action(&fixture, &mut session, buffer, "Next");
    assert_eq!(
        complete(&fixture, &mut session, "retry", &retry),
        CommandOutcome::Applied
    );
    assert_eq!(session.document(buffer).unwrap().text(), "🦀foo\n");
}

#[test]
fn resolving_a_code_action_can_add_but_cannot_replace_an_edit_or_command() {
    let fixture = Fixture::new();
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
doc = open_document(codeActionProvider={"resolveProvider": True},
                    executeCommandProvider={"commands": ["run"]})
command = {"title": "Run", "command": "run", "arguments": [1]}

def edit(text):
    span = {"start": {"line": 0, "character": 2}, "end": {"line": 0, "character": 5}}
    return {"changes": {doc["uri"]: [{"range": span, "newText": text}]}}

def resolve(title, original, added):
    respond(expect("textDocument/codeAction"), [{"title": title, **original}])
    request = expect("codeAction/resolve")
    for key, value in original.items():
        assert request["params"][key] == value, request
    respond(request, {"title": title, **added})

def finish(text):
    changed = expect("textDocument/didChange")
    assert changed["params"]["contentChanges"] == [{"text": text}], changed
    request = expect("workspace/executeCommand")
    assert request["params"]["command"] == "run" and request["params"]["arguments"] == [1]
    respond(request, None)

resolve("Add command", {"edit": edit("bar"), "data": 1}, {"command": command})
finish("🦀bar\n")
resolve("Add edit", {"command": command}, {"edit": edit("baz")})
finish("🦀baz\n")
resolve("Replace edit", {"edit": edit("old"), "data": 2}, {"edit": edit("bad")})
resolve("Replace command", {"command": command}, {"command": {**command, "arguments": [2]}})
respond(expect("textDocument/codeAction"), [{"title": "Direct", "edit": edit("end")}])
expect("textDocument/didChange")
Path("direct").touch()
"#,
    );
    for title in ["Add command", "Add edit"] {
        let apply = select_action(&fixture, &mut session, buffer, title);
        assert!(matches!(
            complete(&fixture, &mut session, title, &apply),
            CommandOutcome::ProjectEdited { transaction, error: None } if transaction.title == title
        ));
    }
    for title in ["Replace edit", "Replace command"] {
        let apply = select_action(&fixture, &mut session, buffer, title);
        assert!(matches!(
            complete(&fixture, &mut session, title, &apply),
            CommandOutcome::Failed { .. }
        ));
        assert_eq!(session.document(buffer).unwrap().text(), "🦀baz\n");
    }

    let direct = select_action(&fixture, &mut session, buffer, "Direct");
    assert!(matches!(
        complete(&fixture, &mut session, "direct", &direct),
        CommandOutcome::ProjectEdited { transaction, error: None } if transaction.title == "Direct"
    ));
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("direct").exists()
    });
    assert_eq!(session.document(buffer).unwrap().text(), "🦀end\n");
}

#[test]
fn command_edits_reject_unsaved_changes_unknown_to_the_executing_server() {
    let fixture = Fixture::new();
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
doc = open_document(codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
other = expect("textDocument/didOpen")["params"]["textDocument"]
assert other["text"] == "Xabc", other
span = {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}
change = {"textDocument": {"uri": other["uri"], "version": other["version"]},
          "edits": [{"range": span, "newText": "Y"}]}
config = {"textDocument": {"uri": Path("config.txt").absolute().as_uri(), "version": None},
          "edits": [{"range": span, "newText": "Z"}]}

respond(expect("textDocument/codeAction"), [{"title": "Both", "command": "run"}])
run = expect("workspace/executeCommand")
send({"id": 33, "method": "workspace/applyEdit",
      "params": {"edit": {"documentChanges": [change, config]}}})
reply = receive()
assert reply["id"] == 33 and reply["result"]["applied"] is False, reply
assert expect("$/cancelRequest")["params"]["id"] == run["id"]
respond(run, None)
respond(expect("textDocument/codeAction"), [{"title": "Other", "edit": {"documentChanges": [change]}}])
"#,
    );
    let mut open_dirty = |path| {
        let id = session.load_file(&fixture.write(path, "abc")).unwrap();
        session
            .edit_document(
                id,
                &[DocumentChange {
                    start: 0,
                    end: 0,
                    insert: "X".into(),
                }],
                None,
            )
            .unwrap();
        id
    };
    let other = open_dirty("other.rs");
    let config = open_dirty("config.txt");
    let both = select_action(&fixture, &mut session, buffer, "Both");
    assert!(matches!(
        complete(&fixture, &mut session, "both", &both),
        CommandOutcome::Failed { .. }
    ));
    for id in [other, config] {
        assert_eq!(session.document(id).unwrap().text(), "Xabc");
    }
    let only_other = select_action(&fixture, &mut session, buffer, "Other");
    assert!(matches!(
        complete(&fixture, &mut session, "other", &only_other),
        CommandOutcome::ProjectEdited { transaction, error: None } if transaction.title == "Other"
    ));
    assert_eq!(session.document(other).unwrap().text(), "Yabc");
    assert_eq!(session.document(config).unwrap().text(), "Xabc");
}

#[test]
fn failed_command_preserves_one_undoable_transaction_for_all_applied_edits() {
    let fixture = Fixture::new();
    let other = fixture.write("other.rs", "old\n");
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
doc = open_document(codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
assert expect("textDocument/didChange")["params"]["contentChanges"] == [{"text": "🦀foo!\n"}]
action = expect("textDocument/codeAction")
respond(action, [{"title": "Change both", "command": "run"}])
command = expect("workspace/executeCommand")
other = Path("other.rs").absolute().as_uri()
span = action["params"]["range"]
first = {doc["uri"]: [{"range": span, "newText": "bar"}],
         other: [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
                  "newText": "new"}]}
second = {doc["uri"]: [{"range": span, "newText": "final"}]}
for i, changes in enumerate([first, second]):
    send({"id": 90 + i, "method": "workspace/applyEdit", "params": {"edit": {"changes": changes}}})
for i in [90, 91]:
    reply = receive()
    while reply.get("method") in ["textDocument/didOpen", "textDocument/didChange"]:
        reply = receive()
    assert reply["id"] == i and reply["result"]["applied"], reply
send({"id": command["id"], "error": {"code": -32603, "message": "command failed"}})
"#,
    );
    session
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 4,
                end: 4,
                insert: "!".into(),
            }],
            None,
        )
        .unwrap();
    let action = select_action(&fixture, &mut session, buffer, "Change both");
    let result = complete(&fixture, &mut session, "run", &action);
    let CommandOutcome::ProjectEdited {
        transaction,
        error: Some(_),
    } = result
    else {
        panic!("expected partial success, got {result:?}");
    };
    assert_eq!(transaction.title, "Change both");
    assert_eq!(transaction.documents.len(), 2);
    let other_id = session.workspace_document_at(&other).unwrap();
    for (id, text, range) in [(buffer, "🦀final!\n", 1..6), (other_id, "new\n", 0..3)] {
        let document = session.document(id).unwrap();
        assert_eq!(document.text(), text);
        let edit = transaction
            .documents
            .iter()
            .find(|edit| edit.buffer_id == id)
            .unwrap();
        assert_eq!(edit.version, document.document_version());
        assert_eq!(edit.modified_before_edit, id == buffer);
        assert_eq!(edit.ranges, [range]);
    }
    assert_eq!(fs::read_to_string(&other).unwrap(), "old\n");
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
    let original = session.document(buffer).unwrap();
    assert_eq!(original.text(), "🦀foo!\n");
    assert!(original.modified());
    assert_eq!(session.document(other_id).unwrap().text(), "old\n");
}

#[test]
fn cancelling_a_query_is_local_to_its_client_and_request_and_ignores_late_replies() {
    let fixture = Fixture::new();
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
open_document(codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
first = expect("textDocument/codeAction")
cancel = expect("$/cancelRequest")
assert cancel["params"]["id"] == first["id"]
second = expect("textDocument/codeAction")
respond(first, [{"title": "Late", "command": "run"}])
respond(second, [{"title": "Current", "command": "run"}])
run = expect("workspace/executeCommand")
during_run = expect("textDocument/codeAction")
assert expect("$/cancelRequest")["params"]["id"] == during_run["id"]
respond(run, None)
"#,
    );
    session.select_client("owner", Some(buffer));
    request_actions(&mut session, buffer, 1);
    session.select_client("other", Some(buffer));
    session.cancel_code_actions(CodeActionRequestId(1));
    session.select_client("owner", Some(buffer));
    session.cancel_code_actions(CodeActionRequestId(1));
    let apply = select_action(&fixture, &mut session, buffer, "Current");
    assert!(session.begin_operation("run", &apply).is_none());
    request_actions(&mut session, buffer, 3);
    session.cancel_code_actions(CodeActionRequestId(42));
    session.cancel_code_actions(CodeActionRequestId(3));
    assert_eq!(
        wait_for_completion(&fixture, &mut session, "run"),
        CommandOutcome::Applied
    );
}

#[test]
fn changed_diagnostic_data_invalidates_ready_and_empty_menus_for_all_clients() {
    let fixture = Fixture::new();
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
doc = open_document(codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
span = {"start": {"line": 0, "character": 2}, "end": {"line": 0, "character": 5}}
def publish(data):
    send({"method": "textDocument/publishDiagnostics", "params": {
        "uri": doc["uri"], "version": doc["version"], "diagnostics": [
            {"range": span, "message": "name", "data": data}
        ]}})
publish(1)
respond(expect("textDocument/codeAction"), [])
respond(expect("textDocument/codeAction"), [{"title": "Old", "command": "run"}])
pending = expect("textDocument/codeAction")
publish(2)
publish(2)
assert expect("$/cancelRequest")["params"]["id"] == pending["id"]
latest = expect("textDocument/codeAction")
assert latest["params"]["context"]["diagnostics"][0]["data"] == 2
publish(2)
respond(latest, [{"title": "New", "command": "run"}])
respond(expect("workspace/executeCommand"), None)
"#,
    );
    wait_for_server(&fixture, &mut session, |session| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|item| item.id == buffer && item.diagnostics.is_some())
    });
    session.select_client("empty", Some(buffer));
    assert!(actions(&fixture, &mut session, buffer).1.is_empty());
    session.select_client("ready", Some(buffer));
    let stale = select_action(&fixture, &mut session, buffer, "Old");
    session.select_client("pending", Some(buffer));
    request_actions(&mut session, buffer, 1);
    wait_for_refresh(&fixture, &mut session, buffer);
    for client in ["empty", "ready"] {
        session.select_client(client, Some(buffer));
        assert!(
            matches!(session.take_language_server_messages().as_slice(), [ServerMessage::RefreshCodeActions { buffer_id }] if *buffer_id == buffer)
        );
    }
    assert!(matches!(
        complete(&fixture, &mut session, "old", &stale),
        CommandOutcome::Failed { .. }
    ));
    let current = select_action(&fixture, &mut session, buffer, "New");
    assert_eq!(
        complete(&fixture, &mut session, "new", &current),
        CommandOutcome::Applied
    );
}

fn wait_for_refresh(fixture: &Fixture, session: &mut Session, buffer: u64) {
    wait_for_server(fixture, session, |session| {
        session.take_language_server_messages().iter().any(|message| {
            matches!(message, ServerMessage::RefreshCodeActions { buffer_id } if *buffer_id == buffer)
        })
    });
}

#[test]
fn another_provider_can_supply_actions_after_an_empty_result() {
    let fixture = Fixture::new();
    let (mut session, buffer) = language_server_session(
        &fixture,
        "🦀foo\n",
        r#""fixer" "linter""#,
        r#"
if sys.argv[1] == "fixer":
    open_document(codeActionProvider=True)
    respond(expect("textDocument/codeAction"), [])
    query = expect("textDocument/codeAction")
    send({"id": query["id"], "error": {"code": -32603, "message": "no result"}})
else:
    import time
    while not Path("start-linter").exists():
        time.sleep(0.01)
    open_document(codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
    respond(expect("textDocument/codeAction"), [{"title": "Lint", "command": "run"}])
    respond(expect("workspace/executeCommand"), None)
"#,
    );
    wait_for_refresh(&fixture, &mut session, buffer);
    assert!(actions(&fixture, &mut session, buffer).1.is_empty());
    fixture.write("start-linter", "");
    wait_for_refresh(&fixture, &mut session, buffer);
    let current = select_action(&fixture, &mut session, buffer, "Lint");
    assert_eq!(
        complete(&fixture, &mut session, "lint", &current),
        CommandOutcome::Applied
    );
}

#[test]
fn queued_edits_cannot_overwrite_another_clients_changes_between_batches() {
    let fixture = Fixture::new();
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
doc = open_document(codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
other = expect("textDocument/didOpen")["params"]["textDocument"]
assert other["text"] == "abc"
action = expect("textDocument/codeAction")
respond(action, [{"title": "Both", "command": "run"}])
command = expect("workspace/executeCommand")
def edit(i, uri, span, text):
    changes = {uri: [{"range": span, "newText": text}]}
    send({"id": i, "method": "workspace/applyEdit", "params": {"edit": {"changes": changes}}})

edit(10, doc["uri"], action["params"]["range"], "bar")
edit(11, other["uri"], {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "Y")
respond(expect("textDocument/codeAction"), [])
for text in ["Xabc", "🦀bar\n"]:
    assert expect("textDocument/didChange")["params"]["contentChanges"] == [{"text": text}]
for i, applied in [(10, True), (11, False)]:
    reply = receive()
    assert reply["id"] == i and reply["result"]["applied"] is applied, reply
assert expect("$/cancelRequest")["params"]["id"] == command["id"]
respond(command, None)
Path("rejected").touch()
"#,
    );
    let other = session
        .load_file(&fixture.write("other.rs", "abc"))
        .unwrap();
    session.select_client("owner", Some(buffer));
    let action = select_action(&fixture, &mut session, buffer, "Both");
    assert!(session.begin_operation("both", &action).is_none());

    // Both callbacks precede the second client's response. Keep the owner parked
    // until the other client edits the second target.
    session.select_client("other", Some(other));
    assert!(actions(&fixture, &mut session, buffer).1.is_empty());
    session
        .edit_document(
            other,
            &[DocumentChange {
                start: 0,
                end: 0,
                insert: "X".into(),
            }],
            None,
        )
        .unwrap();
    session.select_client("owner", Some(buffer));
    let outcome = wait_for_completion(&fixture, &mut session, "both");
    let CommandOutcome::ProjectEdited {
        transaction,
        error: Some(_),
    } = outcome
    else {
        panic!("expected a rejected second edit, got {outcome:?}");
    };
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("rejected").exists()
    });
    assert_eq!(transaction.documents.len(), 1);
    assert_eq!(transaction.documents[0].buffer_id, buffer);
    assert_eq!(session.document(buffer).unwrap().text(), "🦀bar\n");
    assert_eq!(session.document(other).unwrap().text(), "Xabc");
    let undo = CommandAction::ProjectHistory {
        transaction: transaction.id,
        direction: ProjectHistoryDirection::Undo,
    };
    assert!(matches!(
        complete(&fixture, &mut session, "undo", &undo),
        CommandOutcome::ProjectHistoryChanged { .. }
    ));
    assert_eq!(session.document(buffer).unwrap().text(), "🦀foo\n");
    assert_eq!(session.document(other).unwrap().text(), "Xabc");
}

#[test]
fn only_providers_that_received_the_unsaved_source_can_offer_actions() {
    let fixture = Fixture::new();
    let (mut session, buffer) = language_server_session(
        &fixture,
        "🦀foo\n",
        r#""fixer" "linter""#,
        r#"
current = sys.argv[1] == "fixer"
doc = open_document(textDocumentSync={"openClose": True, "change": int(current)},
                    codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
end = 5 if current else 4
span = {"start": {"line": 0, "character": 2}, "end": {"line": 0, "character": end}}
send({"method": "textDocument/publishDiagnostics", "params": {
    "uri": doc["uri"], "diagnostics": [{"message": "ready", "range": span}]}})
if current:
    assert expect("textDocument/didChange")["params"]["contentChanges"] == [{"text": "🦀foo!\n"}]
    respond(expect("textDocument/codeAction"), [{"title": "Current", "command": "run"}])
    respond(expect("workspace/executeCommand"), None)
else:
    request = receive()
    if request["method"] == "textDocument/codeAction":
        respond(request, [{"title": "Stale", "command": "run"}])
"#,
    );
    wait_for_server(&fixture, &mut session, |session| {
        session.snapshot().buffers.iter().any(|summary| {
            summary.id == buffer
                && summary
                    .diagnostics
                    .as_ref()
                    .is_some_and(|diagnostics| diagnostics.ranges.len() == 2)
        })
    });
    session
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 4,
                end: 4,
                insert: "!".into(),
            }],
            None,
        )
        .unwrap();
    let action = select_action(&fixture, &mut session, buffer, "Current");
    assert_eq!(
        complete(&fixture, &mut session, "run", &action),
        CommandOutcome::Applied
    );
}

#[test]
fn an_edit_that_outdates_its_provider_blocks_the_following_command() {
    let fixture = Fixture::new();
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
doc = open_document(textDocumentSync={"openClose": True, "change": 0},
                    codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
action = expect("textDocument/codeAction")
changes = {doc["uri"]: [{"range": action["params"]["range"], "newText": "bar"}]}
respond(action, [{"title": "Both", "edit": {"changes": changes}, "command": {"title": "Run", "command": "run"}}])
request = receive()
if request["method"] == "workspace/executeCommand":
    respond(request, None)
"#,
    );
    let action = select_action(&fixture, &mut session, buffer, "Both");
    assert!(matches!(
        complete(&fixture, &mut session, "both", &action),
        CommandOutcome::ProjectEdited { error: Some(_), .. }
    ));
    assert_eq!(session.document(buffer).unwrap().text(), "🦀bar\n");
}

#[test]
fn a_command_can_finish_after_its_last_edit_outdates_the_provider() {
    let fixture = Fixture::new();
    let (mut session, buffer) = fixer_session(
        &fixture,
        r#"
doc = open_document(textDocumentSync={"openClose": True, "change": 0},
                    codeActionProvider=True, executeCommandProvider={"commands": ["run"]})
action = expect("textDocument/codeAction")
respond(action, [{"title": "Change", "command": "run"}])
command = expect("workspace/executeCommand")
changes = {doc["uri"]: [{"range": action["params"]["range"], "newText": "bar"}]}
send({"id": 10, "method": "workspace/applyEdit", "params": {"edit": {"changes": changes}}})
reply = receive()
assert reply["id"] == 10 and reply["result"]["applied"] is True, reply
Path("applied").touch()
expect("textDocument/didOpen")
respond(command, None)
"#,
    );
    let action = select_action(&fixture, &mut session, buffer, "Change");
    assert!(session.begin_operation("change", &action).is_none());
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("applied").exists()
    });

    // The server waits for a second document before returning the command result.
    session.tick();
    session.load_file(&fixture.write("resume.rs", "")).unwrap();
    let outcome = wait_for_completion(&fixture, &mut session, "change");
    let CommandOutcome::ProjectEdited {
        transaction,
        error: None,
    } = outcome
    else {
        panic!("expected the command to finish successfully, got {outcome:?}");
    };
    assert_eq!(transaction.documents.len(), 1);
    assert_eq!(transaction.documents[0].buffer_id, buffer);
    assert!(!transaction.documents[0].modified_before_edit);
    assert_eq!(session.document(buffer).unwrap().text(), "🦀bar\n");
}
