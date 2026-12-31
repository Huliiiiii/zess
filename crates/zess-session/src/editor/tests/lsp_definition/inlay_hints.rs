use super::*;
use zess_protocol::{InlayHint, InlayHintKind, InlayHintRequest, ServerMessage};

const HINT_SERVER: &str = r#"
doc = open_document(positionEncoding="utf-16", inlayHintProvider=True)
first = expect("textDocument/inlayHint")
Path("pending").touch()
cancel = expect("$/cancelRequest")
assert cancel["params"]["id"] == first["id"]
Path("cancelled").touch()

request = expect("textDocument/inlayHint")
respond(first, [{"position": {"line": 0, "character": 0}, "label": "stale"}])
assert request["params"]["textDocument"]["uri"] == doc["uri"]
assert request["params"]["range"] == {
    "start": {"line": 1, "character": 0}, "end": {"line": 2, "character": 0},
}, request
position = {"line": 1, "character": 2}
respond(request, [
    {"position": {"line": 1, "character": 3}, "label": ": u8", "kind": 1, "paddingLeft": True},
    {"position": position, "label": [{"value": "arg"}, {"value": ":\tx"}],
     "kind": 2, "paddingRight": True},
    {"position": position, "label": "extra"},
    {"position": {"line": 2, "character": 0}, "label": "outside"},
    {"position": {"line": 1, "character": 1}, "label": "inside surrogate pair"},
])

expect("textDocument/inlayHint")
send({"id": 20, "method": "workspace/inlayHint/refresh"})
reply = receive()
if reply.get("method") == "$/cancelRequest":
    reply = receive()
assert reply["id"] == 20 and reply["result"] is None, reply
Path("refreshed").touch()
"#;

#[test]
fn inlay_hints_preserve_label_order_and_padding_only_for_the_requested_viewport() {
    let fixture = Fixture::new();
    let (mut session, buffer_id) = language_server_session(
        &fixture,
        "a\n🦀x\ny\n",
        r#"(options (name "fixer") (only-features (array "inlay-hints")))"#,
        HINT_SERVER,
    );
    wait_for_server(&fixture, &mut session, |session| {
        session
            .snapshot()
            .buffers
            .iter()
            .any(|summary| summary.id == buffer_id && summary.language.inlay_hints)
    });
    let view = session.client_state.focus;
    let version = session.document(buffer_id).unwrap().document_version();
    let request = |id, lines| InlayHintRequest {
        id,
        buffer_id,
        version,
        lines,
    };

    session.request_inlay_hints(view, Some(request(1, 0..1)));
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("pending").exists()
    });
    session.request_inlay_hints(view, None);
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("cancelled").exists()
    });
    let current = request(2, 1..2);
    session.request_inlay_hints(view, Some(current.clone()));
    let mut messages = Vec::new();
    wait_for_server(&fixture, &mut session, |session| {
        messages.extend(session.take_language_server_messages());
        !messages.is_empty()
    });
    let [
        ServerMessage::InlayHints {
            view_id,
            request: received,
            result: Ok(hints),
        },
    ] = messages.as_slice()
    else {
        panic!("expected only the current hints, got {messages:?}");
    };
    assert_eq!(*view_id, view);
    assert_eq!(*received, current);
    assert_eq!(
        hints.as_slice(),
        [
            InlayHint {
                position: 3,
                label: "arg: x".into(),
                kind: InlayHintKind::Parameter,
                padding_left: false,
                padding_right: true
            },
            InlayHint {
                position: 3,
                label: "extra".into(),
                kind: InlayHintKind::Other,
                padding_left: false,
                padding_right: false
            },
            InlayHint {
                position: 4,
                label: ": u8".into(),
                kind: InlayHintKind::Type,
                padding_left: true,
                padding_right: false
            },
        ]
    );

    session.request_inlay_hints(view, Some(request(3, 2..3)));
    wait_for_server(&fixture, &mut session, |_| {
        fixture.0.join("refreshed").exists()
    });
    assert!(matches!(
        session.take_language_server_messages().as_slice(),
        [ServerMessage::RefreshInlayHints { buffer_id: refreshed }] if *refreshed == buffer_id
    ));
}
