use super::fixtures::{Terminal, row_text};
use serde_json::json;
use zess_protocol::{
    ClientMessage, InlayHint, InlayHintKind, InlayHintRequest, TOGGLE_INLAY_HINTS_COMMAND,
};

fn editor(text: &str) -> Terminal {
    let mut terminal = Terminal::document(text);
    terminal.workbench.documents.mark_subscribed(7);
    terminal.state.buffers[0].language.inlay_hints = true;
    terminal
}

fn request(terminal: &mut Terminal) -> InlayHintRequest {
    let active = terminal.active_view();
    let mut messages = terminal.workbench.documents.inlay_hint_requests();
    let Some(ClientMessage::InlayHints {
        view_id,
        request: Some(request),
    }) = messages.next()
    else {
        panic!("expected a visible range request");
    };
    assert_eq!(view_id, active);
    assert!(messages.next().is_none());
    request
}

fn hint() -> InlayHint {
    InlayHint {
        position: 1,
        label: ": i32".into(),
        kind: InlayHintKind::Type,
        padding_left: false,
        padding_right: false,
    }
}

fn assert_no_requests(terminal: &mut Terminal) {
    let mut messages = terminal.workbench.documents.inlay_hint_requests();
    assert!(messages.next().is_none());
}

#[test]
fn toggling_uses_the_focused_splits_options_when_the_command_runs() {
    let mut terminal = editor("x = 1");
    terminal.native("vsplit");
    let mut focused = terminal.state.views[0].clone();
    focused.view_id = terminal.active_view();
    focused.options = Some(json!({"inlay-hints":true}));
    terminal.state.views.push(focused);
    terminal.native(TOGGLE_INLAY_HINTS_COMMAND);
    terminal.state.views[1].options = None;
    terminal.render();
    assert_no_requests(&mut terminal);

    terminal.native(TOGGLE_INLAY_HINTS_COMMAND);
    terminal.render();
    let mut views = terminal
        .workbench
        .documents
        .inlay_hint_requests()
        .map(|message| {
            let ClientMessage::InlayHints {
                view_id,
                request: Some(_),
            } = message
            else {
                panic!("both splits should request hints");
            };
            view_id
        })
        .collect::<Vec<_>>();
    views.sort_unstable();
    assert_eq!(
        views,
        [terminal.state.views[0].view_id, terminal.active_view()]
    );
}

#[test]
fn refresh_rejects_late_hints_for_the_same_version_and_range() {
    let mut terminal = editor("x = 1");
    terminal.render();
    assert_no_requests(&mut terminal);
    terminal.native(TOGGLE_INLAY_HINTS_COMMAND);
    terminal.render();
    let first = request(&mut terminal);
    assert_eq!(first.lines, 0..1);
    let view = terminal.active_view();
    assert!(terminal.workbench.documents.refresh_inlay_hints(7));
    terminal.render();
    let second = request(&mut terminal);
    let documents = &mut terminal.workbench.documents;
    assert!(
        !documents
            .receive_inlay_hints(view, &first, Ok(vec![hint()]))
            .unwrap()
    );
    assert!(
        documents
            .receive_inlay_hints(view, &second, Ok(vec![hint()]))
            .unwrap()
    );
    assert!(row_text(&terminal.render().rows[0]).contains("x: i32 = 1"));
    terminal.native(TOGGLE_INLAY_HINTS_COMMAND);
    assert!(row_text(&terminal.render().rows[0]).contains("x = 1"));
    assert_no_requests(&mut terminal);
}

#[test]
fn empty_and_failed_ranges_are_reused_until_the_view_moves_outside_coverage() {
    let mut terminal = editor(&"abc\n".repeat(200));
    terminal.state.views[0].options = Some(json!({"inlay-hints":true}));
    terminal.render();
    let view = terminal.active_view();
    let start = request(&mut terminal);
    assert!(start.lines.contains(&0) && !start.lines.contains(&199));
    terminal
        .workbench
        .documents
        .receive_inlay_hints(view, &start, Ok(Vec::new()))
        .unwrap();
    terminal.native("move-right");
    terminal.render();
    assert_no_requests(&mut terminal);

    terminal.native("goto-file-end");
    terminal.render();
    let end = request(&mut terminal);
    assert!(end.lines.contains(&199) && !end.lines.contains(&0));
    let error = zess_error::ErrorReport::message("unavailable");
    assert!(
        terminal
            .workbench
            .documents
            .receive_inlay_hints(view, &end, Err(error))
            .is_err()
    );
    terminal.render();
    assert_no_requests(&mut terminal);
}

#[test]
fn zoom_cancels_only_the_hidden_split_and_editing_cancels_the_other() {
    let mut terminal = editor("x = 1");
    terminal.native(TOGGLE_INLAY_HINTS_COMMAND);
    terminal.render();
    let hidden = terminal.active_view();
    let first = request(&mut terminal);
    terminal.native("vsplit");
    terminal.render();
    let active = terminal.active_view();
    let second = request(&mut terminal);

    terminal.workbench.toggle_pane_zoom();
    terminal.render();
    let cancelled = |terminal: &mut Terminal, view, request: &InlayHintRequest| {
        let documents = &mut terminal.workbench.documents;
        let messages: Vec<_> = documents.inlay_hint_requests().collect();
        assert!(
            matches!(messages.as_slice(), [ClientMessage::InlayHints { view_id, request: None }] if *view_id == view)
        );
        assert!(
            !documents
                .receive_inlay_hints(view, request, Ok(vec![hint()]))
                .unwrap()
        );
    };
    cancelled(&mut terminal, hidden, &first);
    terminal
        .workbench
        .documents
        .paste(7, active, "abc")
        .unwrap();
    terminal.render();
    cancelled(&mut terminal, active, &second);
}

#[test]
fn a_metadata_change_refreshes_pending_and_visible_hints_in_every_split() {
    use zess_protocol::document::{DocumentEvent, DocumentHistory, DocumentSnapshot};
    let mut terminal = editor("x = 1");
    terminal.native(TOGGLE_INLAY_HINTS_COMMAND);
    terminal.render();
    let left = terminal.active_view();
    let mut visible = request(&mut terminal);
    terminal.native("vsplit");
    terminal.render();
    let right = terminal.active_view();
    let mut pending = request(&mut terminal);
    for language in [None, Some("rust"), Some("workspace-only"), None] {
        let documents = &mut terminal.workbench.documents;
        assert!(
            documents
                .receive_inlay_hints(left, &visible, Ok(vec![hint()]))
                .unwrap()
        );
        assert!(row_text(&terminal.render().rows[0]).contains("x: i32 = 1"));
        let snapshot = DocumentSnapshot {
            buffer_id: 7,
            version: 1,
            text: "x = 1".into(),
            path: Some("example.rs".into()),
            language: language.map(str::to_owned),
            readonly: false,
            modified: false,
            history: DocumentHistory::default(),
        };
        terminal
            .workbench
            .apply_document(DocumentEvent::Snapshot(snapshot.clone()), &terminal.state)
            .unwrap();
        assert!(
            !terminal
                .workbench
                .documents
                .receive_inlay_hints(right, &pending, Ok(vec![hint()]))
                .unwrap()
        );
        assert!(!row_text(&terminal.render().rows[0]).contains(": i32"));
        let mut requests = terminal
            .workbench
            .documents
            .inlay_hint_requests()
            .map(|message| {
                let ClientMessage::InlayHints {
                    view_id,
                    request: Some(request),
                } = message
                else {
                    panic!("each split needs fresh hints")
                };
                (view_id, request)
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        visible = requests.remove(&left).unwrap();
        pending = requests.remove(&right).unwrap();
        terminal
            .workbench
            .apply_document(DocumentEvent::Snapshot(snapshot), &terminal.state)
            .unwrap();
        terminal.render();
        assert_no_requests(&mut terminal);
    }
}

#[test]
fn capability_changes_during_a_prefix_keep_valid_bindings_and_consume_cancelled_keys() {
    use zess_protocol::{CODE_ACTION_COMMAND, CODE_ACTION_KEY_SCOPE, INLAY_HINTS_KEY_SCOPE};
    let mut terminal = editor("x = 1");
    terminal.bindings(&[
        ("text", "normal", &["i"], "insert"),
        ("text", "normal", &["a"], "append"),
        (
            CODE_ACTION_KEY_SCOPE,
            "normal",
            &["space", "a"],
            CODE_ACTION_COMMAND,
        ),
        (
            INLAY_HINTS_KEY_SCOPE,
            "normal",
            &["space", "i"],
            TOGGLE_INLAY_HINTS_COMMAND,
        ),
    ]);
    terminal.state.buffers[0].language.code_action = true;
    terminal.key("space");
    terminal.state.buffers[0].language.inlay_hints = false;
    assert!(matches!(
        terminal.key("a").as_slice(),
        [super::Effect::CodeActions(_)]
    ));
    for key in ["a", "i"] {
        terminal.state.buffers[0].language.inlay_hints = true;
        terminal.state.buffers[0].language.code_action = true;
        terminal.key("space");
        terminal.state.buffers[0].language.inlay_hints = false;
        terminal.state.buffers[0].language.code_action = false;
        assert!(terminal.key(key).is_empty());
        assert_eq!(
            terminal.workbench.documents.mode(7, terminal.active_view()),
            Some("normal")
        );
    }
}
