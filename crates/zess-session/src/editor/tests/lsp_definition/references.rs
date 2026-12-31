use super::*;
use zess_protocol::resource::{PositionEncoding, ReferenceLocation};

fn references_session(fixture: &Fixture, scenario: &str) -> (Session, u64) {
    let (mut session, buffer) = language_server_session(
        fixture,
        "// 🦀name\n// 🦀name();\n",
        r#"(options (name "fixer") (only-features (array "goto-reference")))"#,
        scenario,
    );
    wait_for_server(fixture, &mut session, |session| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|summary| summary.id == buffer && summary.language.references)
    });
    (session, buffer)
}

fn request(buffer_id: u64) -> CommandAction {
    CommandAction::GotoReferences {
        buffer_id,
        row: 0,
        column: 4,
    }
}

#[test]
fn references_include_the_declaration_and_jump_only_when_one_location_is_found() {
    let fixture = Fixture::new();
    let (mut session, buffer) = references_session(
        &fixture,
        r#"
doc = open_document(referencesProvider=True)
for result in [None, [{"uri": doc["uri"], "range": {
    "start": {"line": 1, "character": 5}, "end": {"line": 1, "character": 9}
}}]]:
    request = expect("textDocument/references")
    assert request["params"] == {
        "textDocument": {"uri": doc["uri"]},
        "position": {"line": 0, "character": 5},
        "context": {"includeDeclaration": True},
    }, request
    respond(request, result)
"#,
    );
    let (scopes, mode) = session.key_context();
    let binding = session.scripts.as_ref().unwrap().resolve_keys_ids(
        &scopes,
        mode,
        &["g".into(), "r".into()],
    );
    assert!(
        matches!(binding, KeyResolution::Command(command) if command == zess_protocol::GOTO_REFERENCES_COMMAND)
    );

    assert_eq!(session.begin_operation("empty", &request(buffer)), None);
    assert!(
        matches!(wait_for_completion(&fixture, &mut session, "empty"), CommandOutcome::Message { message } if !message.is_empty())
    );

    assert_eq!(session.begin_operation("single", &request(buffer)), None);
    let version = session.document(buffer).unwrap().document_version();
    assert_eq!(
        wait_for_completion(&fixture, &mut session, "single"),
        CommandOutcome::DefinitionFound {
            source_buffer_id: buffer,
            source_version: version,
            buffer_id: buffer,
            position: "// 🦀name\n// 🦀".chars().count(),
            version,
        }
    );
}

#[test]
fn multiple_references_preserve_encoded_ranges_in_file_order_without_opening_files() {
    let fixture = Fixture::new();
    let target = fixture.write("other.rs", "name();\n");
    let (mut session, buffer) = references_session(
        &fixture,
        r#"
doc = open_document(referencesProvider=True, positionEncoding="utf-8")
request = expect("textDocument/references")
assert request["params"]["position"] == {"line": 0, "character": 7}
def reference(uri, line, start):
    return {"uri": uri, "range": {
        "start": {"line": line, "character": start},
        "end": {"line": line, "character": start + 4},
    }}
respond(request, [
    reference((Path.cwd() / "other.rs").as_uri(), 0, 0),
    reference(doc["uri"], 1, 7),
    reference(doc["uri"], 0, 7),
    reference(doc["uri"], 1, 7),
])
"#,
    );
    let before = session.snapshot().workspace.buffers;
    let source = session.document(buffer).unwrap();
    let path = source.path().unwrap().to_owned();
    let version = source.document_version();
    assert_eq!(session.begin_operation("many", &request(buffer)), None);
    assert_eq!(
        wait_for_completion(&fixture, &mut session, "many"),
        CommandOutcome::ReferencesFound {
            source_buffer_id: buffer,
            source_version: version,
            locations: vec![
                ReferenceLocation {
                    path: path.clone(),
                    start: (0, 7),
                    end: (0, 11),
                    encoding: PositionEncoding::Utf8,
                },
                ReferenceLocation {
                    path,
                    start: (1, 7),
                    end: (1, 11),
                    encoding: PositionEncoding::Utf8,
                },
                ReferenceLocation {
                    path: target.canonicalize().unwrap(),
                    start: (0, 0),
                    end: (0, 4),
                    encoding: PositionEncoding::Utf8,
                },
            ],
        }
    );
    assert_eq!(session.snapshot().workspace.buffers, before);
}

#[test]
fn references_from_an_earlier_source_version_cannot_open_a_target() {
    let fixture = Fixture::new();
    fixture.write("other.rs", "name();\n");
    let (mut session, buffer) = references_session(
        &fixture,
        r#"
open_document(referencesProvider={})
request = expect("textDocument/references")
expect("textDocument/didChange")
respond(request, [{"uri": (Path.cwd() / "other.rs").as_uri(), "range": {
    "start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}
}}])
"#,
    );
    let before = session.snapshot().workspace.buffers;
    assert_eq!(session.begin_operation("stale", &request(buffer)), None);
    session
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 4,
                end: 8,
                insert: "other".into(),
            }],
            None,
        )
        .unwrap();
    assert!(matches!(
        wait_for_completion(&fixture, &mut session, "stale"),
        CommandOutcome::Failed { .. }
    ));
    assert_eq!(session.snapshot().workspace.buffers, before);
}
