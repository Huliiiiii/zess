use std::time::{Duration, Instant};

use zess_protocol::{ClientMessage, resource::ResourceRequest};

use super::*;

fn outline_frame(terminal: &mut Terminal, text: &str) -> Frame {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        terminal.workbench.poll_syntax();
        let frame = terminal.render();
        if frame.rows.iter().any(|row| row_text(row).contains(text)) {
            return frame;
        }
        assert!(Instant::now() < deadline, "Outline never displayed {text}");
        std::thread::yield_now();
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The outline interaction edits the local document and uses its updated symbols before checking that the jump needed no page request."
)]
fn outline_keys_use_the_current_local_document_without_a_page_request() {
    let source = "fn first() {}\nmod nest {\n    fn inner() {}\n}\n";
    let mut terminal = Terminal::document(source);
    terminal
        .workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 7,
                version: 2,
                text: source.into(),
                path: Some("example.rs".into()),
                language: Some("rust".into()),
                modified: false,
                readonly: false,
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &terminal.state,
        )
        .unwrap();

    let mut bindings = Registry::<()>::default();
    bindings.register_builtin_outline(());
    bindings.buffer_command("outline.toggle", "Toggle children", "outline", "toggle");
    bindings.buffer_command("outline.open", "Go to symbol", "outline", "open");
    bindings.mode("outline", "filter");
    for (name, scope, mode, keys) in [
        ("outline", "text", "normal", &["space", "o"][..]),
        ("outline.toggle", "outline", "normal", &["Tab"]),
        ("outline.open", "outline", "normal", &["Enter"]),
        ("data.filter", "filter-list", "normal", &["/"]),
        ("prompt.cancel", "global", "prompt", &["Esc"]),
    ] {
        if matches!(name, "data.filter" | "prompt.cancel") {
            bindings.register_action(
                name,
                name,
                zess_plugin::CommandScope::Workspace,
                CommandImplementation::Native,
            );
        }
        bindings.binding(scope, mode, keys, name);
    }
    let mut catalog = bindings.binding_catalog();
    catalog.status.builtin_statuslines.insert("default".into());
    terminal.workbench.set_catalog(catalog);

    assert!(terminal.key("space").is_empty());
    assert!(terminal.key("o").is_empty());
    let frame = outline_frame(&mut terminal, "function_item inner");
    terminal.mouse(MouseKind::Press, cell(&frame, "mod_item nest"));
    assert!(terminal.key("Tab").is_empty());
    let frame = terminal.render();
    assert!(
        frame
            .rows
            .iter()
            .all(|row| !row_text(row).contains("function_item inner"))
    );
    assert!(terminal.key("Tab").is_empty());
    let frame = terminal.render();
    terminal.mouse(MouseKind::Press, cell(&frame, "function_item inner"));
    assert!(terminal.key("/").is_empty());
    assert!(
        terminal
            .workbench
            .paste("local_only", &terminal.state)
            .unwrap()
            .is_empty()
    );
    let frame = terminal.render();
    assert!(
        frame
            .rows
            .iter()
            .all(|row| !row_text(row).contains("function_item inner"))
    );

    terminal
        .workbench
        .documents
        .edit(7, 1, |text| {
            text.replace_line_range(1, 1..1, "fn local_only() {}\n".into())
        })
        .unwrap();
    let frame = outline_frame(&mut terminal, "function_item local_only");
    assert!(
        frame
            .rows
            .iter()
            .all(|row| !row_text(row).contains("mod_item nest"))
    );
    assert!(
        terminal
            .workbench
            .documents
            .synchronized_version(7)
            .is_none()
    );
    assert!(terminal.key("Esc").is_empty());
    assert!(terminal.key("Enter").is_empty());
    assert_eq!(
        terminal
            .workbench
            .documents
            .text(7)
            .unwrap()
            .view(1)
            .cursor()
            .0,
        3
    );
    assert!(terminal.workbench.pages.take_requests().is_empty());
}

#[test]
fn replacing_the_outline_statusline_with_a_script_subscribes_the_open_page() {
    let mut terminal = Terminal::document("fn item() {}\n");
    let mut registry = Registry::<()>::default();
    registry.register_builtin_outline(());
    registry.update_view_options(OUTLINE, [("statusline".into(), json!(""))]);
    let mut catalog = registry.binding_catalog();
    catalog.status.view_options = registry.all_view_options();
    terminal.workbench.set_catalog(catalog.clone());
    terminal.workbench.pages.set_source_buffer(Some(7));
    terminal.workbench.pages.open(OUTLINE, Value::Null);
    assert!(terminal.workbench.pages.take_requests().is_empty());

    catalog.status.builtin_statuslines.insert("default".into());
    catalog.status.view_options.insert(
        OUTLINE.into(),
        json!({ "statusline": "custom-outline-status" }),
    );
    terminal.workbench.set_catalog(catalog);
    let requests = terminal.workbench.pages.take_requests();
    assert!(matches!(
        requests.as_slice(),
        [
            ClientMessage::Resource {
                request: ResourceRequest::Subscribe { source, .. }
            }
        ] if source.kind.as_str() == OUTLINE
    ));
}
