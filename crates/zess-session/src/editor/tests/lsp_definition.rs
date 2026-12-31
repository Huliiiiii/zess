use std::{
    process::Output,
    sync::atomic::{AtomicUsize, Ordering},
};

use zess_platform::{
    Cancellation, NativeFileSystem, OutputMode, OwnedProcess, ProcessError, ProcessRunner,
    ProcessSpec, SystemProcessRunner,
};
use zess_protocol::{CommandAction, CommandOutcome, document::DocumentChange};
use zess_watcher::NativeWatchBackend;

use super::*;

mod code_actions;
mod inlay_hints;
mod references;

struct DefinitionServer {
    script: PathBuf,
    launches: AtomicUsize,
}

impl ProcessRunner for DefinitionServer {
    fn output(
        &self,
        spec: &ProcessSpec,
        input: Option<&[u8]>,
        cancellation: &dyn Cancellation,
    ) -> std::result::Result<Output, ProcessError> {
        SystemProcessRunner.output(spec, input, cancellation)
    }

    fn spawn(&self, spec: &ProcessSpec) -> std::result::Result<OwnedProcess, ProcessError> {
        assert_eq!(spec.program, "rust-analyzer");
        let launch = self.launches.fetch_add(1, Ordering::Relaxed) + 1;
        let mut command = ProcessSpec::new("python3");
        command
            .arg(&self.script)
            .arg(launch.to_string())
            .current_dir(spec.cwd.as_ref().unwrap());
        command.stderr = OutputMode::Discard;
        SystemProcessRunner.spawn(&command)
    }
}

const SERVER_PROTOCOL: &str = r#"
import json
from pathlib import Path
import sys

def receive():
    length = None
    for line in sys.stdin.buffer:
        if not line.strip():
            break
        name, value = line.decode("ascii").split(":", 1)
        if name.lower() == "content-length":
            length = int(value)
    if length is None:
        raise EOFError
    return json.loads(sys.stdin.buffer.read(length))

def send(message):
    body = json.dumps({"jsonrpc": "2.0", **message}).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
    sys.stdout.buffer.flush()

def respond(request, result):
    send({"id": request["id"], "result": result})
"#;

fn language_server_session(
    fixture: &Fixture,
    text: &str,
    servers: &str,
    scenario: &str,
) -> (Session, u64) {
    const PRELUDE: &str = r#"
import traceback

def report_error(*error):
    Path("server-error").write_text("".join(traceback.format_exception(*error)))

sys.excepthook = report_error

def expect(method):
    request = receive()
    assert request.get("method") == method, (method, request)
    return request

def open_document(**capabilities):
    respond(expect("initialize"), {"capabilities": {
        "textDocumentSync": {"openClose": True, "change": 1},
        **capabilities,
    }})
    expect("initialized")
    return expect("textDocument/didOpen")["params"]["textDocument"]
"#;
    const SHUTDOWN: &str = r#"
while True:
    request = receive()
    if request["method"] == "shutdown":
        respond(request, None)
    if request["method"] == "exit":
        break
"#;
    fixture.write("Cargo.toml", "");
    let source = fixture.write("main.rs", text);
    fixture.write(
        "server.py",
        &format!("{SERVER_PROTOCOL}{PRELUDE}{scenario}{SHUTDOWN}"),
    );
    let config = fixture.write(
        "init.w",
        &format!(
            r#"require "zess/config"
configure
  language rust
    language-servers : array {servers}
  language-server fixer
    command "python3"
    args : array "server.py" "fixer"
  language-server linter
    command "python3"
    args : array "server.py" "linter"
  language-server clangd
    command "python3"
    args : array "server.py" "clangd"
"#
        ),
    );
    let mut session = Session::new(fixture.0.clone(), &[source], Some(config)).unwrap();
    let buffer = session.snapshot().workspace.current.unwrap();
    (session, buffer)
}

fn wait_for_server(
    fixture: &Fixture,
    session: &mut Session,
    mut ready: impl FnMut(&mut Session) -> bool,
) {
    let error = fixture.0.join("server-error");
    wait_until(session, |session| {
        if let Ok(traceback) = fs::read_to_string(&error) {
            panic!("{traceback}");
        }
        ready(session)
    });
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

#[test]
fn symbol_copy_returns_a_qualified_name_only_for_a_single_target() {
    use zess_protocol::{ServerMessage, SymbolPosition};

    let fixture = Fixture::new();
    let (mut session, buffer) = language_server_session(
        &fixture,
        "save\n🦀u.save(1)\n",
        r#""clangd""#,
        r#"
document = open_document(definitionProvider=True, positionEncoding="utf-16")
target = {"name": "save", "containerName": "api::User::", "usr": "c:@N@api@S@User@F@save#I#"}
request = expect("textDocument/symbolInfo")
assert request["params"] == {"textDocument": {"uri": document["uri"]}, "position": {"line": 0, "character": 0}}
respond(request, [target])
request = expect("textDocument/symbolInfo")
assert request["params"]["position"] == {"line": 1, "character": 5}
respond(request, {**target, "containerName": "api::User"})
request = expect("textDocument/symbolInfo")
respond(request, [target, {**target, "usr": "c:@N@api@S@User@F@save#d#"}])
"#,
    );
    wait_for_server(&fixture, &mut session, |session| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|summary| summary.id == buffer && summary.language.symbol_name)
    });
    let catalog = session.binding_catalog();
    assert!(matches!(
        catalog.implementation("copy-word"),
        Some(zess_plugin::BindingCommand::Request(HostRequest::Action { name, .. }))
            if name == "copy-symbol-name"
    ));
    session.input("C-y");
    session.input("w");
    assert_eq!(
        std::mem::take(&mut session.client_state.clipboard_writes),
        ["save"]
    );
    session.input("C-y");
    session.input("C-s");
    wait_for_server(&fixture, &mut session, |session| {
        !session.client_state.clipboard_writes.is_empty()
    });
    assert_eq!(
        std::mem::take(&mut session.client_state.clipboard_writes),
        ["api::User::save"]
    );

    let position = SymbolPosition {
        buffer_id: buffer,
        version: session.document(buffer).unwrap().document_version(),
        row: 1,
        column: 4,
    };
    for (id, expected) in [(1, Some("api::User::save")), (2, None)] {
        session.request_symbol_name(id, position.clone());
        let mut replies = Vec::new();
        wait_for_server(&fixture, &mut session, |session| {
            replies.extend(session.take_language_server_messages());
            !replies.is_empty()
        });
        assert!(matches!(
            replies.as_slice(),
            [ServerMessage::SymbolName { id: reply, name }] if *reply == id && name.as_deref() == expected
        ));
    }
}

#[test]
fn formatting_discards_edits_after_the_document_changes() {
    let fixture = Fixture::new();
    let (mut session, buffer) = language_server_session(
        &fixture,
        "foo\n",
        r#"(options (name "fixer") (only-features (array "format")))"#,
        r#"
document = open_document(documentFormattingProvider=True)
request = expect("textDocument/formatting")
assert request["params"]["textDocument"]["uri"] == document["uri"]
assert request["params"]["options"] == {"tabSize": 4, "insertSpaces": True}
Path("requested").touch()
expect("textDocument/didChange")
respond(request, [{"range": {"start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 3}},
                   "newText": "bar"}])
"#,
    );
    wait_for_server(&fixture, &mut session, |session| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|summary| summary.id == buffer && summary.language.format)
    });
    let action = CommandAction::FormatDocument {
        buffer_id: buffer,
        version: session.document(buffer).unwrap().document_version(),
    };
    assert!(session.begin_operation("format", &action).is_none());
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("requested").exists()
    });
    session
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 3,
                end: 3,
                insert: "!".into(),
            }],
            None,
        )
        .unwrap();
    assert!(matches!(
        wait_for_completion(&fixture, &mut session, "format"),
        CommandOutcome::Failed { .. }
    ));
    assert_eq!(session.document(buffer).unwrap().text(), "foo!\n");
}

const DEFINITION_SERVER: &str = r#"
try:
    init = receive()
    root = Path.cwd()
    assert init["method"] == "initialize"
    assert init["params"]["rootUri"] == root.as_uri()
    assert (root / "Cargo.toml").is_file()
    respond(init, {"capabilities": {
        "textDocumentSync": {"openClose": True, "change": 2},
        "definitionProvider": True,
    }})
    assert receive()["method"] == "initialized"
    opened = receive()
    assert opened["method"] == "textDocument/didOpen"
    doc = opened["params"]["textDocument"]
    uri = (root / "src/main.rs").as_uri()
    assert doc["uri"] == uri
    assert doc["languageId"] == "rust"
    assert doc["text"] == "// a🦀foo()\n"
    changed = receive()
    assert changed["method"] == "textDocument/didChange"
    params = changed["params"]
    assert params["textDocument"]["version"] > doc["version"]
    assert params["contentChanges"] == [{
        "text": "// a🦀name()\n",
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}},
    }]
    definition = receive()
    assert definition["method"] == "textDocument/definition"
    assert definition["params"] == {
        "textDocument": {"uri": uri},
        "position": {"line": 0, "character": 6},
    }
    respond(definition, [{
        "targetUri": (root / "src/target def.rs").as_uri(),
        "targetRange": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 9}},
        "targetSelectionRange": {"start": {"line": 1, "character": 5}, "end": {"line": 1, "character": 9}},
    }])
    while True:
        request = receive()
        if request["method"] == "shutdown":
            respond(request, None)
        if request["method"] == "exit":
            break
except EOFError:
    pass
except AssertionError:
    import traceback
    Path("server-error").write_text(traceback.format_exc())
    raise
"#;

const DIAGNOSTIC_SERVER: &str = r#"
def diagnostic(row, start, end):
    return {
        "range": {
            "start": {"line": row, "character": start},
            "end": {"line": row, "character": end},
        },
        "message": "fixture diagnostic",
    }

def publish(uri, diagnostics, version=None):
    params = {"uri": uri, "diagnostics": diagnostics}
    if version is not None:
        params["version"] = version
    send({"method": "textDocument/publishDiagnostics", "params": params})

try:
    init = receive()
    assert init["params"]["capabilities"]["textDocument"]["publishDiagnostics"]["versionSupport"]
    respond(init, {"capabilities": {
        "textDocumentSync": {"openClose": True, "change": 1, "save": True},
        "positionEncoding": "utf-16",
    }})
    assert receive()["method"] == "initialized"
    opened = receive()
    assert opened["method"] == "textDocument/didOpen"
    doc = opened["params"]["textDocument"]
    uri = doc["uri"]
    publish(uri, [diagnostic(1, 1, 4), diagnostic(0, 6, 9)], doc["version"])
    publish((Path.cwd() / "other.rs").as_uri(), [diagnostic(0, 0, 1)], doc["version"])

    changed = receive()
    assert changed["method"] == "textDocument/didChange"
    current = changed["params"]["textDocument"]["version"]
    publish(uri, [diagnostic(0, 1, 3)], current)
    publish(uri, [], doc["version"])
    send({"id": 10, "method": "workspace/configuration", "params": {"items": []}})
    assert receive()["id"] == 10
    Path("diagnostics-ack").touch()

    saved = receive()
    assert saved["method"] == "textDocument/didSave"
    publish(uri, [])
    while True:
        request = receive()
        if request["method"] == "shutdown":
            respond(request, None)
        if request["method"] == "exit":
            break
except EOFError:
    pass
except AssertionError:
    import traceback
    Path("server-error").write_text(traceback.format_exc())
    raise
"#;

const RESTARTING_SERVER: &str = r#"
try:
    respond(receive(), {"capabilities": {
        "textDocumentSync": {"openClose": True, "change": 2},
        "definitionProvider": True,
    }})
    assert receive()["method"] == "initialized"
    documents = set()
    while True:
        request = receive()
        method = request["method"]
        if method == "textDocument/didOpen":
            documents.add(request["params"]["textDocument"]["uri"])
        elif method == "textDocument/definition":
            uri = request["params"]["textDocument"]["uri"]
            assert uri in documents
            if sys.argv[1] == "1":
                break
            position = {"line": 0, "character": 1}
            respond(request, {"uri": uri, "range": {"start": position, "end": position}})
        elif method == "shutdown":
            respond(request, None)
        elif method == "exit":
            break
except EOFError:
    pass
"#;

#[cfg(unix)]
#[test]
fn user_language_settings_select_the_file_language_and_launch_its_server() {
    const CHILD: &str = "ZESS_TEST_USER_LANGUAGE_SETTINGS";
    if std::env::var_os(CHILD).is_none() {
        let fixture = Fixture::new();
        let config = fixture.0.join("config/zess");
        fs::create_dir_all(&config).unwrap();
        let script = fixture.write(
            "custom-server.py",
            &format!(
                "{SERVER_PROTOCOL}{}",
                r#"
assert sys.argv[1:] == ["argument with spaces"]
respond(receive(), {"capabilities": {
    "textDocumentSync": {"openClose": True, "change": 2},
    "definitionProvider": True,
}})
assert receive()["method"] == "initialized"
opened = receive()
assert opened["method"] == "textDocument/didOpen"
assert opened["params"]["textDocument"]["languageId"] == "custom-rust"
Path("server-opened").touch()
while True:
    request = receive()
    if request["method"] == "shutdown":
        respond(request, None)
    if request["method"] == "exit":
        break
"#
            ),
        );
        fs::write(
            config.join("language-settings.w"),
            format!(
                r#"require "zess/config"
configure
  language rust
    file-types : array "zess-test-rust"
    language-id "module-rust"
  language-server rust-analyzer
    command "python3"
    args : array {} "argument with spaces"
"#,
                serde_json::to_string(script.to_str().unwrap()).unwrap()
            ),
        )
        .unwrap();
        fs::write(
            config.join("init.w"),
            r#"require "language-settings"
configure
  editor
    scroll-lines 5
  language rust
    language-id "custom-rust"
"#,
        )
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "editor::tests::lsp_definition::user_language_settings_select_the_file_language_and_launch_its_server",
            ])
            .env(CHILD, &fixture.0)
            .env("XDG_CONFIG_HOME", fixture.0.join("config"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let workspace = PathBuf::from(std::env::var_os(CHILD).unwrap());
    let config = workspace.join("config/zess/init.w");
    let source = workspace.join("main.zess-test-rust");
    fs::write(&source, "fn main() {}\n").unwrap();
    let mut session = Session::new(workspace.clone(), &[source], Some(config)).unwrap();
    let buffer = session.snapshot().workspace.current.unwrap();
    assert_eq!(
        session.document(buffer).unwrap().language_id(),
        Some("rust")
    );
    let local =
        zess_text::TextBuffer::new_with_path("fn main() {}\n", Path::new("main.zess-test-rust"));
    assert_eq!(local.language_id(), Some("rust"));
    assert_eq!(session.snapshot().editor_options.scroll_lines, 5);
    wait_until(&mut session, |_| workspace.join("server-opened").is_file());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The definition request uses the edited document, and the same exchange checks server capability, target identity, and conversion of the selection range."
)]
fn definitions_use_the_current_document_and_the_servers_selection_range() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join("project/src")).unwrap();
    fixture.write("project/Cargo.toml", "");
    let source = fixture.write("project/src/main.rs", "// a🦀foo()\n");
    let target = fixture.write(
        "project/src/target def.rs",
        "header\n// 🐱name declared here\n",
    );
    let script = fixture.write(
        "server.py",
        &format!("{SERVER_PROTOCOL}{DEFINITION_SERVER}"),
    );
    let services = NativeServices::with_backends(
        &fixture.0,
        Arc::new(NativeFileSystem),
        Arc::new(DefinitionServer {
            script,
            launches: AtomicUsize::new(0),
        }),
        Arc::new(NativeWatchBackend),
    )
    .unwrap();
    let mut session = Session::with_services(fixture.0.clone(), &[source], None, services).unwrap();
    let buffer = session.snapshot().workspace.current.unwrap();
    let binding = |session: &Session| {
        let (scopes, mode) = session.key_context();
        session
            .scripts
            .as_ref()
            .unwrap()
            .resolve_keys_ids(&scopes, mode, &["g".into(), "d".into()])
    };

    assert!(
        !session
            .snapshot()
            .buffers
            .iter()
            .find(|summary| summary.id == buffer)
            .unwrap()
            .language
            .definition
    );
    assert!(matches!(binding(&session), KeyResolution::Unbound));
    wait_until(&mut session, |session| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|summary| summary.id == buffer && summary.language.definition)
    });
    assert!(
        matches!(binding(&session), KeyResolution::Command(command) if command == zess_protocol::GOTO_DEFINITION_COMMAND)
    );
    session
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 5,
                end: 8,
                insert: "name".into(),
            }],
            None,
        )
        .unwrap();
    assert_eq!(
        session.begin_operation(
            "definition",
            &CommandAction::GotoDefinition {
                buffer_id: buffer,
                row: 0,
                column: 5,
            }
        ),
        None
    );

    wait_until(&mut session, |session| {
        !session.client_state.operation_completions.is_empty()
    });
    let outcomes = session.take_operation_completions();
    let expected_error =
        fs::read_to_string(fixture.0.join("project/server-error")).unwrap_or_default();
    let [
        (
            _,
            CommandOutcome::DefinitionFound {
                source_buffer_id,
                source_version,
                buffer_id,
                position,
                version,
            },
        ),
    ] = outcomes.as_slice()
    else {
        panic!("expected a definition location, got {outcomes:?}\n{expected_error}");
    };
    assert_eq!(*source_buffer_id, buffer);
    assert_eq!(
        *source_version,
        session.document(buffer).unwrap().document_version()
    );
    let text = session.document(*buffer_id).unwrap();
    assert_eq!(text.path(), Some(target.canonicalize().unwrap().as_path()));
    assert_eq!(*position, "header\n// 🐱".chars().count());
    assert_eq!(*version, text.document_version());
}

#[test]
fn diagnostic_keys_select_versioned_language_server_ranges_until_the_server_clears_them() {
    let fixture = Fixture::new();
    fixture.write("Cargo.toml", "");
    let source = fixture.write("main.rs", "// a🦀foo()\nvalue\n");
    let script = fixture.write(
        "server.py",
        &format!("{SERVER_PROTOCOL}{DIAGNOSTIC_SERVER}"),
    );
    let services = NativeServices::with_backends(
        &fixture.0,
        Arc::new(NativeFileSystem),
        Arc::new(DefinitionServer {
            script,
            launches: AtomicUsize::new(0),
        }),
        Arc::new(NativeWatchBackend),
    )
    .unwrap();
    let mut session = Session::with_services(fixture.0.clone(), &[source], None, services).unwrap();
    let buffer = session.snapshot().workspace.current.unwrap();
    let view = session.client_state.focus;
    let diagnostics = |session: &mut Session| {
        session
            .snapshot()
            .buffers
            .into_iter()
            .find(|summary| summary.id == buffer)
            .unwrap()
            .diagnostics
    };
    let selection = |session: &Session| {
        let selection = session.document(buffer).unwrap().view(view).selection();
        let range = selection.primary();
        (range.anchor, range.head)
    };
    wait_until(&mut session, |session| diagnostics(session).is_some());
    let initial = diagnostics(&mut session).unwrap();
    assert_eq!(initial.ranges, [5..8, 12..15]);
    assert!(
        !session
            .snapshot()
            .buffers
            .iter()
            .find(|summary| summary.id == buffer)
            .unwrap()
            .language
            .definition
    );

    for (keys, expected) in [
        (&["2", "]", "d"][..], (5, 8)),
        (&["]", "d"], (12, 15)),
        (&["]", "d"], (12, 15)),
        (&["[", "d"], (15, 12)),
        (&["[", "d"], (8, 5)),
        (&["[", "d"], (8, 5)),
        (&["]", "D"], (12, 15)),
        (&["[", "D"], (5, 8)),
    ] {
        for key in keys {
            session.input(key);
        }
        assert_eq!(selection(&session), expected, "{keys:?}");
    }

    session
        .edit_document(
            buffer,
            &[DocumentChange {
                start: 0,
                end: 0,
                insert: " ".into(),
            }],
            None,
        )
        .unwrap();
    assert!(diagnostics(&mut session).is_none());
    wait_until(&mut session, |_| {
        fixture.0.join("diagnostics-ack").is_file()
    });
    let refreshed = diagnostics(&mut session).unwrap();
    assert_ne!(refreshed.version, initial.version);
    assert_eq!(refreshed.ranges.as_slice(), std::slice::from_ref(&(1..3)));
    session.command("write").unwrap();
    wait_until(&mut session, |session| diagnostics(session).is_none());
    let previous = selection(&session);
    session.input("]");
    session.input("D");
    assert_eq!(selection(&session), previous);
}

#[test]
fn attaching_a_document_restores_definitions_after_the_server_exits() {
    let fixture = Fixture::new();
    fixture.write("Cargo.toml", "");
    let source = fixture.write("main.rs", "fn main() {}\n");
    fixture.write("other.rs", "fn other() {}\n");
    let script = fixture.write(
        "server.py",
        &format!("{SERVER_PROTOCOL}{RESTARTING_SERVER}"),
    );
    let server = Arc::new(DefinitionServer {
        script,
        launches: AtomicUsize::new(0),
    });
    let services = NativeServices::with_backends(
        &fixture.0,
        Arc::new(NativeFileSystem),
        server.clone(),
        Arc::new(NativeWatchBackend),
    )
    .unwrap();
    let mut session = Session::with_services(fixture.0.clone(), &[source], None, services).unwrap();
    let buffer = session.snapshot().workspace.current.unwrap();
    let supports_definition = |session: &mut Session, buffer| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|summary| summary.id == buffer && summary.language.definition)
    };
    let request = CommandAction::GotoDefinition {
        buffer_id: buffer,
        row: 0,
        column: 0,
    };

    wait_until(&mut session, |session| supports_definition(session, buffer));
    assert_eq!(session.begin_operation("interrupted", &request), None);
    wait_until(&mut session, |session| {
        !session.client_state.operation_completions.is_empty()
    });
    assert!(matches!(
        session.take_operation_completions().as_slice(),
        [(operation, CommandOutcome::Failed { error: zess_error::ErrorReport { message, .. } })]
            if operation == "interrupted" && message.contains("language server closed its output")
    ));
    assert!(!supports_definition(&mut session, buffer));

    for _ in 0..20 {
        session.tick();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.launches.load(Ordering::Relaxed), 1);

    let Some(CommandOutcome::DocumentOpened { buffer_id: other }) = session.begin_operation(
        "open",
        &CommandAction::OpenDocument {
            path: Some("other.rs".into()),
        },
    ) else {
        panic!("expected the second Rust document to open");
    };
    wait_until(&mut session, |session| {
        supports_definition(session, buffer) && supports_definition(session, other)
    });
    assert_eq!(server.launches.load(Ordering::Relaxed), 2);

    assert_eq!(session.begin_operation("recovered", &request), None);
    wait_until(&mut session, |session| {
        !session.client_state.operation_completions.is_empty()
    });
    assert!(matches!(
        session.take_operation_completions().as_slice(),
        [(operation, CommandOutcome::DefinitionFound { buffer_id, position: 1, .. })]
            if operation == "recovered" && *buffer_id == buffer
    ));
}
