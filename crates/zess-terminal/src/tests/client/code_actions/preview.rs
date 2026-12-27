use super::*;
use zess_protocol::{
    CodeActionChange, CodeActionChangeId, CodeActionPreview, CodeActionPreviewFile,
    CodeActionPreviewId, CodeActionSelection,
};

pub(super) fn bind_keys(registry: &mut Registry<()>) {
    let ready = "lsp-code-action-preview-ready";
    let select = "lsp-code-action-preview-select";
    for (scope, key, command) in [
        ("lsp-code-action-picker", "C-p", "code-action.preview"),
        ("lsp-code-action-preview", "Esc", "code-action.back"),
        (ready, "Enter", "code-action.apply"),
        (ready, "Down", "code-action.next-change"),
        (select, "space", "code-action.toggle-change"),
        (select, "f", "code-action.toggle-file"),
        (select, "a", "code-action.toggle-all"),
    ] {
        registry.register_action(
            command,
            command,
            zess_plugin::CommandScope::focused(&[scope]),
            CommandImplementation::Native,
        );
        registry.binding(scope, "prompt", &[key], command);
    }
}

fn preview_key() -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL))
}

fn open_preview() -> VecDeque<Option<Event>> {
    VecDeque::from([
        key(KeyCode::Char(' ')),
        key(KeyCode::Char('a')),
        None,
        None,
        Some(preview_key()),
        None,
    ])
}

fn change(id: usize, line: usize) -> CodeActionChange {
    CodeActionChange {
        id: CodeActionChangeId(id),
        original_line: line,
        modified_line: line,
        context_before: String::new(),
        removed: "old_name\n".into(),
        added: "new_name\n".into(),
        context_after: String::new(),
    }
}

fn preview(id: u64, path: &str, command: Option<&str>) -> ServerMessage {
    ServerMessage::CodeActionPreview {
        menu: CodeActionMenuId(19),
        preview: CodeActionPreviewId(id),
        result: Ok(CodeActionPreview {
            files: vec![
                CodeActionPreviewFile {
                    path: path.into(),
                    modified_before_edit: false,
                    changes: vec![change(17, 0), change(31, 8)],
                },
                CodeActionPreviewFile {
                    path: "src/lib.rs".into(),
                    modified_before_edit: false,
                    changes: vec![change(42, 0)],
                },
            ],
            command: command.map(str::to_owned),
        }),
    }
}

#[test]
fn reopening_a_filtered_action_ignores_the_cancelled_preview_and_restores_the_picker() {
    let mut response = menu(1);
    let ServerMessage::CodeActions {
        result: Ok(list), ..
    } = &mut response
    else {
        unreachable!()
    };
    list.items.push(CodeActionItem {
        title: "Inline variable".into(),
        kind: None,
        server: "test".into(),
        preferred: false,
    });
    let (sent, output) = exchange(
        initial(),
        vec![
            (4, vec![response]),
            (10, vec![preview(1, "cancelled.rs", None)]),
            (12, vec![preview(2, "current.rs", None)]),
        ],
        VecDeque::from([
            key(KeyCode::Char(' ')),
            key(KeyCode::Char('a')),
            None,
            None,
            Some(Event::Paste("inline".into())),
            key(KeyCode::Down),
            Some(preview_key()),
            key(KeyCode::Esc),
            Some(preview_key()),
            None,
            key(KeyCode::Enter),
            None,
            key(KeyCode::Esc),
            key(KeyCode::Down),
            key(KeyCode::Enter),
            None,
            None,
        ]),
        None,
    );
    let requests: Vec<_> = sent
        .iter()
        .filter_map(|message| match message {
            ClientMessage::PreviewCodeAction {
                menu,
                index,
                preview,
            } => Some((*menu, *preview, Some(*index))),
            ClientMessage::CancelCodeActionPreview { menu, preview } => {
                Some((*menu, *preview, None))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        requests,
        [
            (CodeActionMenuId(19), CodeActionPreviewId(1), Some(2)),
            (CodeActionMenuId(19), CodeActionPreviewId(1), None),
            (CodeActionMenuId(19), CodeActionPreviewId(2), Some(2)),
            (CodeActionMenuId(19), CodeActionPreviewId(2), None),
        ]
    );
    assert!(!output.contains("cancelled.rs"));
    assert!(output.contains("current.rs"));
    assert_eq!(
        actions(&sent),
        [&CommandAction::ApplyCodeAction {
            menu: CodeActionMenuId(19),
            index: 1,
        }]
    );
}

#[test]
fn empty_selection_keeps_the_preview_open_for_file_and_change_selection() {
    let mut events = open_preview();
    events.extend([
        key(KeyCode::Char('a')),
        key(KeyCode::Enter),
        key(KeyCode::Char('f')),
        key(KeyCode::Down),
        key(KeyCode::Char('?')),
        key(KeyCode::Char('q')),
        key(KeyCode::Char(' ')),
        key(KeyCode::Enter),
        None,
        None,
    ]);
    let (sent, output) = exchange(
        initial(),
        vec![
            (4, vec![menu(1)]),
            (6, vec![preview(1, "src/main.rs", None)]),
        ],
        events,
        None,
    );
    assert!(output.contains("Help:"));
    assert_eq!(
        actions(&sent),
        [&CommandAction::ApplyCodeActionPreview {
            menu: CodeActionMenuId(19),
            preview: CodeActionPreviewId(1),
            selection: CodeActionSelection::Selected(vec![CodeActionChangeId(17)]),
        }]
    );
    assert!(!sent.iter().any(|message| matches!(
        message,
        ClientMessage::CancelCodeActionPreview { .. } | ClientMessage::DismissCodeActions { .. }
    )));
}

#[test]
fn a_preview_with_a_command_applies_all_changes_before_later_input() {
    let mut updated = source();
    updated.version = 2;
    updated.text = "new_name".into();
    let mut events = open_preview();
    events.extend([
        key(KeyCode::Char(' ')),
        key(KeyCode::Enter),
        key(KeyCode::Char('i')),
        key(KeyCode::Char('x')),
    ]);
    events.resize(16, None);
    let (sent, output) = exchange(
        initial(),
        vec![
            (4, vec![menu(1)]),
            (6, vec![preview(1, "src/main.rs", Some("finishRename"))]),
            (
                12,
                vec![
                    ServerMessage::Document(DocumentEvent::Snapshot(updated)),
                    completed(1, CommandOutcome::Applied),
                ],
            ),
        ],
        events,
        None,
    );
    assert!(output.contains("finishRename"));
    assert_eq!(
        actions(&sent),
        [&CommandAction::ApplyCodeActionPreview {
            menu: CodeActionMenuId(19),
            preview: CodeActionPreviewId(1),
            selection: CodeActionSelection::All,
        }]
    );
    assert_eq!(edits(&sent), [(2, "x")]);
}

#[test]
fn an_unavailable_preview_leaves_the_action_executable_from_the_picker() {
    let mut events = open_preview();
    events.extend([key(KeyCode::Enter), None, None]);
    let sent = run(
        vec![
            (4, vec![menu(1)]),
            (
                6,
                vec![ServerMessage::CodeActionPreview {
                    menu: CodeActionMenuId(19),
                    preview: CodeActionPreviewId(1),
                    result: Err(zess_error::ErrorReport::message("command only")),
                }],
            ),
        ],
        events,
    );
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::PreviewCodeAction {
            menu: CodeActionMenuId(19),
            index: 0,
            ..
        }
    )));
    assert_eq!(
        actions(&sent),
        [&CommandAction::ApplyCodeAction {
            menu: CodeActionMenuId(19),
            index: 0,
        }]
    );
}

#[test]
fn refreshing_while_help_is_open_prevents_a_late_preview_from_taking_focus() {
    let mut events = open_preview();
    events.extend([
        key(KeyCode::Char('?')),
        None,
        None,
        key(KeyCode::Char('q')),
        key(KeyCode::Char('i')),
        key(KeyCode::Char('x')),
        None,
        None,
    ]);
    let (sent, output) = exchange(
        initial(),
        vec![
            (4, vec![menu(1)]),
            (8, vec![ServerMessage::RefreshCodeActions { buffer_id: 7 }]),
            (9, vec![preview(1, "expired.rs", None)]),
        ],
        events,
        None,
    );
    assert!(output.contains("Help:"));
    assert!(!output.contains("expired.rs"));
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::PreviewCodeAction {
            menu: CodeActionMenuId(19),
            preview: CodeActionPreviewId(1),
            ..
        }
    )));
    assert!(sent.iter().any(|message| matches!(
        message,
        ClientMessage::DismissCodeActions {
            menu: CodeActionMenuId(19)
        }
    )));
    assert_eq!(edits(&sent), [(1, "x")]);
}
