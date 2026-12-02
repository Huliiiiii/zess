use super::*;
use zess_plugin::{CommandImplementation, Registry};
use zess_ui::{FrameRow, Span};

mod rendering;

fn commands() -> Registry<()> {
    let mut registry = Registry::default();
    for id in [
        "command-prompt",
        "prompt.submit",
        "prompt.complete-next",
        "prompt.cancel",
    ] {
        registry.register_action(id, id, CommandImplementation::Native);
    }
    registry.register_action(
        "custom.align",
        "Align selected lines",
        CommandImplementation::External(()),
    );
    registry.register_command_line("custom.align", "arrange-lines");
    registry.register_command_alias("al", "arrange-lines");
    for (mode, keys, command) in [
        ("normal", vec![":"], "command-prompt"),
        ("normal", vec!["space", "a"], "al"),
        ("prompt", vec!["Enter"], "prompt.submit"),
        ("prompt", vec!["Tab"], "prompt.complete-next"),
        ("prompt", vec!["Esc"], "prompt.cancel"),
    ] {
        registry.keymap.map(
            "global",
            mode,
            keys.into_iter().map(String::from).collect(),
            Some(command.into()),
        );
    }
    registry
}

fn send(editor: &mut ClientEditor, key: &str) -> ClientInput {
    editor
        .handle_key(
            key,
            KeyContext {
                scopes: &["global", "text"],
                mode: "normal",
                command_buffer_kind: None,
            },
            60,
            10,
        )
        .unwrap()
}

fn frame_at_width(editor: &ClientEditor, width: u16) -> Frame {
    let mut frame = Frame {
        width,
        height: 10,
        rows: vec![
            FrameRow {
                spans: vec![Span {
                    text: "document".into(),
                    style: String::new(),
                    base_style: None,
                }]
            };
            9
        ],
        ..Frame::default()
    };
    editor.render(&mut frame, &["global", "text"], "normal");
    frame
}

fn frame(editor: &ClientEditor) -> Frame {
    frame_at_width(editor, 60)
}

#[test]
fn the_command_prompt_completes_only_commands_for_its_buffer() {
    use zess_plugin::PluginRegistrar;

    let mut registry = commands();
    for kind in ["files", "git", "git-commit-files"] {
        registry.buffer_command(
            &format!("{kind}.yank-absolute-path"),
            "Yank absolute paths",
            kind,
            "yank-absolute-path",
        );
    }
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog());
    let key = |editor: &mut ClientEditor, key| {
        editor
            .handle_key(
                key,
                KeyContext {
                    scopes: &["global", "data", "git"],
                    mode: "normal",
                    command_buffer_kind: Some("git"),
                },
                60,
                10,
            )
            .unwrap()
    };
    assert!(matches!(key(&mut editor, ":"), ClientInput::Consumed));
    for letter in ["y", "a", "n", "k"] {
        assert!(matches!(key(&mut editor, letter), ClientInput::Consumed));
    }
    let rows = frame(&editor)
        .rows
        .iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert!(
        rows.iter()
            .any(|row| row.contains("git.yank-absolute-path"))
    );
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("files.yank-absolute-path"))
    );

    assert!(matches!(key(&mut editor, "Tab"), ClientInput::Consumed));
    assert!(matches!(
        key(&mut editor, "Enter"),
        ClientInput::Command { name, .. } if name == "git.yank-absolute-path"
    ));
}

#[test]
fn an_explicit_command_name_is_submitted_even_when_unavailable_in_the_buffer() {
    use zess_plugin::PluginRegistrar;

    let mut registry = commands();
    registry.buffer_command("files.open", "Open source file", "files", "open");
    registry.register_command_alias("al", "files.open");
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog());
    assert!(matches!(send(&mut editor, ":"), ClientInput::Consumed));
    assert!(editor.paste("al"));
    assert!(matches!(
        send(&mut editor, "Enter"),
        ClientInput::Command { name, .. } if name == "files.open"
    ));
}

fn editor_with_help() -> ClientEditor {
    let mut registry = commands();
    registry.keymap.register_scope("global", "Everywhere");
    registry.keymap.register_scope("text", "Document");
    for (scope, mode, key, command) in [
        ("global", "normal", "F1", "help"),
        ("global", "normal", "C-k", "focus-up"),
        ("text", "normal", "s", "save"),
        ("data", "normal", "/", "data.filter"),
        ("help", "normal", "p", "help.pin"),
        ("global", "prompt", "C-u", "prompt.clear"),
        ("global", "prompt", "A-r", "prompt.toggle-regex"),
    ] {
        registry.register_action(command, command, CommandImplementation::Native);
        registry
            .keymap
            .map(scope, mode, vec![key.into()], Some(command.into()));
    }
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog());
    send(&mut editor, "F1");
    editor
}

#[test]
fn help_reports_no_matching_bindings_for_a_group_name_alone() {
    let mut editor = editor_with_help();
    send(&mut editor, "/");
    assert_eq!(frame(&editor).prompt, "filter:");
    assert!(editor.paste("Everywhere"));
    let input = frame(&editor);
    assert_eq!(input.prompt, "filter:Everywhere");
    assert_eq!(input.cursor, Some((17, 9)));
    assert_eq!(
        input.rows[1].spans[0].text.trim_end(),
        "No matching bindings"
    );
}

#[test]
fn pinned_help_keeps_its_applied_query_visible_when_focus_moves() {
    let mut editor = editor_with_help();
    send(&mut editor, "p");
    send(&mut editor, "/");
    send(&mut editor, "A-r");
    assert!(editor.paste("command-prompt"));
    let help_title = |frame: &Frame| frame.rows[4].spans[0].text.trim_end().to_owned();
    let editing = frame(&editor);
    assert_eq!(editing.prompt, "filter(re):command-prompt");
    assert_eq!(help_title(&editing), "Help: Document");
    send(&mut editor, "Enter");
    send(&mut editor, "C-k");

    let filtered = frame(&editor);
    assert!(filtered.prompt.is_empty());
    assert_eq!(
        help_title(&filtered),
        "Help: Document · Filter (re): command-prompt"
    );
    assert_eq!(help_title(&frame_at_width(&editor, 14)), "Help: Document");
}

#[test]
fn help_shows_only_the_groups_with_matching_bindings() {
    let mut editor = editor_with_help();
    send(&mut editor, "/");
    assert!(editor.paste("command-prompt"));
    send(&mut editor, "Enter");

    let filtered = frame(&editor);
    assert_eq!(filtered.rows[1].spans[0].text.trim_end(), "Everywhere");
    assert!(
        filtered.rows[2]
            .spans
            .iter()
            .any(|span| span.style == "ui.match" && span.text == "command-prompt")
    );
    assert!(filtered.rows[3].spans[0].text.trim_end().is_empty());

    send(&mut editor, "/");
    assert_eq!(frame(&editor).prompt, "filter:command-prompt");
    send(&mut editor, "C-u");
    send(&mut editor, "Enter");

    let cleared = frame(&editor);
    assert!(cleared.prompt.is_empty());
    assert_eq!(cleared.rows[1].spans[0].text.trim_end(), "Document");
    assert!(
        cleared
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| { span.text.contains("Align selected lines") })
    );
}

#[test]
fn key_hints_identify_the_script_that_receives_a_completed_chord() {
    let mut editor = ClientEditor::default();
    editor.set_catalog(commands().binding_catalog());
    assert!(matches!(send(&mut editor, " "), ClientInput::Consumed));
    let frame = frame(&editor);
    assert!(frame.prompt.is_empty());
    assert!(
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.trim() == "space")
    );
    assert!(
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains("Align selected lines"))
    );
    let ClientInput::Command { name, argument } = send(&mut editor, "a") else {
        panic!("no command")
    };
    assert_eq!(name, "custom.align");
    assert_eq!(argument, json!({}));
}

#[test]
fn command_completion_submits_the_registered_action_with_its_arguments() {
    let mut editor = ClientEditor::default();
    editor.set_catalog(commands().binding_catalog());
    for key in [":", "a", "l", "Tab"] {
        assert!(matches!(send(&mut editor, key), ClientInput::Consumed));
    }
    assert_eq!(frame(&editor).prompt, ":arrange-lines");
    assert!(editor.paste(" row\r\n三"));
    assert_eq!(frame(&editor).prompt, ":arrange-lines row 三");
    let ClientInput::Command { name, argument } = send(&mut editor, "Enter") else {
        panic!("no command")
    };
    assert_eq!(name, "custom.align");
    assert_eq!(argument, json!({ "argument": "row 三" }));
    assert!(!editor.prompt_active());
}

#[test]
fn keyboard_and_mouse_argument_completions_preserve_the_command_alias() {
    let mut registry = commands();
    registry.set_command_argument_completions("custom.align", vec!["left".into(), "right".into()]);
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog());

    assert!(matches!(send(&mut editor, ":"), ClientInput::Consumed));
    assert!(editor.paste("al  "));
    let candidates = frame(&editor).rows[8]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    assert_eq!(
        candidates.split_whitespace().collect::<Vec<_>>(),
        ["left", "right"]
    );
    assert!(matches!(send(&mut editor, "Tab"), ClientInput::Consumed));
    assert_eq!(frame(&editor).prompt, ":al  right");
    assert!(editor.mouse(
        &MouseEvent {
            kind: MouseKind::Press,
            column: 0,
            row: 8,
        },
        60,
        10,
    ));
    assert_eq!(frame(&editor).prompt, ":al  left");
    let ClientInput::Command { name, argument } = send(&mut editor, "Enter") else {
        panic!("no command");
    };
    assert_eq!(name, "custom.align");
    assert_eq!(argument, json!({ "argument": "left" }));
}

#[test]
fn replacing_the_native_prompt_command_runs_the_registered_script() {
    let mut registry = commands();
    registry.register_action(
        "command-prompt",
        "A custom prompt",
        CommandImplementation::External(()),
    );
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog());
    let ClientInput::Command { name, .. } = send(&mut editor, ":") else {
        panic!("no command")
    };
    assert_eq!(name, "command-prompt");
    assert!(!editor.prompt_active());
}

#[test]
fn a_minibuffer_uses_its_own_bindings_for_query_edits_and_submission() {
    let mut registry = commands();
    registry.register_action(
        "prompt.toggle-regex",
        "Toggle regex",
        CommandImplementation::Native,
    );
    registry.keymap.map(
        "find",
        "prompt",
        vec!["Tab".into()],
        Some("prompt.toggle-regex".into()),
    );
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog());
    editor.open_prompt(
        "find".into(),
        "中".into(),
        vec!["global".into(), "minibuffer".into(), "find".into()],
        Some(QueryKind::Plain),
    );
    assert!(matches!(
        send(&mut editor, "Tab"),
        ClientInput::Prompt(PromptEvent::Changed)
    ));
    assert!(matches!(editor.query_kind(), Some(QueryKind::Regex)));
    assert_eq!(frame(&editor).prompt, "find(re):中");
    assert!(matches!(
        send(&mut editor, "文"),
        ClientInput::Prompt(PromptEvent::Changed)
    ));
    assert!(matches!(
        send(&mut editor, "Enter"),
        ClientInput::Prompt(PromptEvent::Submit)
    ));
    assert_eq!(editor.prompt_text(), "中文");
    editor.set_prompt_error("try a different query".into());
    let frame = frame(&editor);
    assert!(
        frame
            .rows
            .last()
            .unwrap()
            .spans
            .iter()
            .any(|span| span.text.trim_end() == "try a different query")
    );
    assert!(matches!(
        send(&mut editor, "Esc"),
        ClientInput::Prompt(PromptEvent::Cancel)
    ));
}
