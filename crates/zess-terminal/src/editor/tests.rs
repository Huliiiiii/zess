use super::*;
use zess_plugin::{CommandImplementation, Registry};
use zess_ui::{FrameRow, Span};

mod picker;
mod rendering;

fn commands() -> Registry<()> {
    let mut registry = Registry::default();
    for id in [
        "command-prompt",
        "prompt.submit",
        "prompt.complete-next",
        "prompt.cancel",
    ] {
        registry.register_action(
            id,
            id,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
    }
    registry.register_action(
        "custom.align",
        "Align selected lines",
        zess_plugin::CommandScope::Workspace,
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
                scopes: &["global", "text"].map(|name| editor.identities.intern_scope(name)),
                mode: ModeId::NORMAL,
                command_buffer_kind: None,
                focused_scope: None,
                prefix_target: None,
                hint_group: None,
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
    editor.render(
        &mut frame,
        &KeyContext {
            scopes: &["global", "text"].map(|name| editor.identities.intern_scope(name)),
            mode: ModeId::NORMAL,
            command_buffer_kind: None,
            focused_scope: None,
            prefix_target: None,
            hint_group: None,
        },
    );
    frame
}

fn frame(editor: &ClientEditor) -> Frame {
    frame_at_width(editor, 60)
}

#[test]
fn theme_prefix_completes_in_text_and_a_diff_alias_is_rejected() {
    use zess_plugin::{CommandScope, PluginRegistrar};

    let mut registry = commands();
    registry.register_command(
        "theme",
        "Switch themes",
        CommandScope::Workspace,
        CommandImplementation::External(()),
    );
    registry.command(
        "git.diff.layout.toggle",
        "Switch Git comparison layout",
        CommandScope::focused(&["git-diff-editor"]),
        HostRequest::Action {
            name: "git.diff.layout.toggle".into(),
            argument: serde_json::Value::Null,
        },
    );
    registry.command_alias("toggle-layout-alias", "git.diff.layout.toggle");
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());

    send(&mut editor, ":");
    editor.paste("the");
    send(&mut editor, "Tab");
    assert_eq!(editor.prompt_text(), "theme");
    send(&mut editor, "Esc");

    send(&mut editor, ":");
    editor.paste("toggle-layout-alias");
    assert!(
        editor
            .handle_key(
                "Enter",
                KeyContext {
                    scopes: &["global", "text"].map(|name| editor.identities.intern_scope(name)),
                    mode: ModeId::NORMAL,
                    command_buffer_kind: None,
                    focused_scope: None,
                    prefix_target: None,
                    hint_group: None,
                },
                60,
                10,
            )
            .is_err()
    );
}

#[test]
fn session_manager_excludes_workspace_commands_from_completion_and_submit() {
    use zess_plugin::CommandScope;

    let mut registry = commands();
    for action in ["command-prompt", "prompt.submit", "prompt.complete-next"] {
        registry.register_action(
            action,
            action,
            CommandScope::focused(&["global"]),
            CommandImplementation::Native,
        );
    }
    registry.register_command(
        "theme",
        "Switch themes",
        CommandScope::Workspace,
        CommandImplementation::External(()),
    );
    registry.register_command(
        "session.manager.attach",
        "Attach session",
        CommandScope::focused(&["session-manager"]),
        CommandImplementation::External(()),
    );
    let mut editor = ClientEditor::session_manager();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    let key = |editor: &mut ClientEditor, key| {
        editor.handle_key(
            key,
            KeyContext {
                scopes: &["global", "data", "session-manager"]
                    .map(|name| editor.identities.intern_scope(name)),
                mode: ModeId::NORMAL,
                command_buffer_kind: None,
                focused_scope: None,
                prefix_target: None,
                hint_group: None,
            },
            60,
            10,
        )
    };

    key(&mut editor, ":").unwrap();
    assert!(editor.paste("the"));
    key(&mut editor, "Tab").unwrap();
    assert_eq!(editor.prompt_text(), "the");
    editor.paste("me");
    let error = key(&mut editor, "Enter")
        .err()
        .expect("theme requires an open workspace");
    assert_eq!(error.to_string(), "command theme requires a workspace");

    key(&mut editor, ":").unwrap();
    assert!(editor.paste("session.manager.a"));
    key(&mut editor, "Tab").unwrap();
    assert!(
        matches!(key(&mut editor, "Enter").unwrap(), ClientInput::Command(CommandInvocation { name, .. }) if name == "session.manager.attach")
    );
}

#[test]
fn pasting_into_a_command_prompt_inserts_line_breaks_as_spaces() {
    let mut editor = ClientEditor::default();
    editor.set_catalog(commands().binding_catalog(), editor.identities.clone());
    assert!(matches!(send(&mut editor, ":"), ClientInput::Consumed));
    assert!(editor.paste("write\nnew\r\nexit"));
    assert!(editor.command_prompt_active());
    let prompt = editor.prompt.as_ref().unwrap();
    assert_eq!(prompt.text, "write new exit");
    assert_eq!(prompt.cursor, "write new exit".len());
}

#[test]
fn the_command_prompt_completes_only_commands_for_its_buffer() {
    use zess_plugin::PluginRegistrar;

    let mut registry = commands();
    for (kind, command) in [
        ("files", "files.yank-absolute-path"),
        ("git-sidebar", "git.sidebar.yank-absolute-path"),
        ("git-commit-files", "git.commit-files.yank-absolute-path"),
    ] {
        registry.buffer_command(command, "Yank absolute paths", kind, "yank-absolute-path");
    }
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    let key = |editor: &mut ClientEditor, key| {
        editor
            .handle_key(
                key,
                KeyContext {
                    scopes: &["global", "data", "git-sidebar"]
                        .map(|name| editor.identities.intern_scope(name)),
                    mode: ModeId::NORMAL,
                    command_buffer_kind: Some("git-sidebar"),
                    focused_scope: None,
                    prefix_target: None,
                    hint_group: None,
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
            .any(|row| row.contains("git.sidebar.yank-absolute-path"))
    );
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("files.yank-absolute-path"))
    );

    assert!(matches!(
        key(&mut editor, "Enter"),
        ClientInput::Command(CommandInvocation { name, .. }) if name == "git.sidebar.yank-absolute-path"
    ));
}

#[test]
fn an_exact_alias_reports_its_required_buffer_when_unavailable() {
    use zess_plugin::PluginRegistrar;

    let mut registry = commands();
    registry.buffer_command("files.open", "Open source file", "files", "open");
    registry.register_command_alias("al", "files.open");
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    assert!(matches!(send(&mut editor, ":"), ClientInput::Consumed));
    assert!(editor.paste("al"));
    let error = editor
        .handle_key(
            "Enter",
            KeyContext {
                scopes: &["global", "text"].map(|name| editor.identities.intern_scope(name)),
                mode: ModeId::NORMAL,
                command_buffer_kind: None,
                focused_scope: None,
                prefix_target: None,
                hint_group: None,
            },
            60,
            10,
        )
        .err()
        .expect("the exact alias should require the Files buffer");
    assert_eq!(error.to_string(), "command requires a files buffer (al)");
}

fn help_registry() -> Registry<()> {
    let mut registry = commands();
    registry.keymap.register_scope("global", "Everywhere");
    registry.keymap.register_scope("text", "Document");
    for (scope, mode, key, command) in [
        ("global", "normal", "F1", "help"),
        ("global", "normal", "C-k", "focus-up"),
        ("text", "normal", "s", "save"),
        ("filter-list", "normal", "/", "data.filter"),
        ("data", "normal", "G", "data.goto-last"),
        ("help", "normal", "p", "help.pin"),
        ("global", "prompt", "C-u", "prompt.clear"),
        ("global", "prompt", "A-r", "prompt.toggle-regex"),
    ] {
        registry.register_action(
            command,
            command,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry
            .keymap
            .map(scope, mode, vec![key.into()], Some(command.into()));
    }
    registry
}

fn editor_with_help() -> ClientEditor {
    let mut editor = ClientEditor::default();
    editor.set_catalog(help_registry().binding_catalog(), editor.identities.clone());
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
fn help_rejects_invalid_filter_submission_until_the_query_is_corrected() {
    let mut editor = editor_with_help();
    send(&mut editor, "/");
    send(&mut editor, "A-r");
    assert!(editor.paste("command-prompt"));
    assert!(editor.paste("["));
    send(&mut editor, "Enter");

    let invalid = frame(&editor);
    assert_eq!(invalid.prompt, "filter(re):command-prompt[");
    assert!(
        invalid.rows.last().unwrap().spans[0]
            .text
            .contains("Invalid regex")
    );
    assert!(
        invalid.rows[2]
            .spans
            .iter()
            .any(|span| span.style == "ui.match" && span.text == "command-prompt")
    );

    send(&mut editor, "C-u");
    assert!(editor.paste("save"));
    send(&mut editor, "Enter");
    let corrected = frame(&editor);
    assert!(corrected.prompt.is_empty());
    assert_eq!(
        corrected.rows[0].spans[0].text.trim_end(),
        "Help: Document · Filter (re): save"
    );
}

#[test]
fn escaping_a_help_filter_restores_the_selection_and_viewport_after_bindings_refresh() {
    fn entries(registry: &mut Registry<()>, keys: impl Iterator<Item = char>) {
        for key in keys {
            let key = key.to_string();
            let command = format!("entry-{key}");
            registry.register_action(
                &command,
                &format!("Entry {key}"),
                zess_plugin::CommandScope::Workspace,
                CommandImplementation::Native,
            );
            registry
                .keymap
                .map("text", "normal", vec![key], Some(command));
        }
    }

    let mut registry = help_registry();
    entries(&mut registry, 'b'..='p');
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    send(&mut editor, "F1");
    send(&mut editor, "/");
    assert!(editor.paste("Entry"));
    send(&mut editor, "Enter");
    send(&mut editor, "G");
    assert!(editor.mouse(
        &MouseEvent {
            kind: MouseKind::ScrollDown,
            column: 0,
            row: 2
        },
        60,
        10,
    ));
    let before = frame(&editor);
    let first_binding = &before.rows[2].spans;
    assert!(!first_binding[0].text.trim_start().starts_with('b'));
    let selected = before
        .rows
        .iter()
        .position(|row| {
            row.spans
                .iter()
                .any(|span| span.style == "selection" && span.text.trim() == "p")
        })
        .unwrap();

    send(&mut editor, "/");
    send(&mut editor, "C-u");
    assert!(editor.paste("absent"));
    entries(&mut registry, ['a', 'q'].into_iter());
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    send(&mut editor, "Esc");

    let restored = frame(&editor);
    assert_eq!(
        restored.rows[0].spans[0].text.trim_end(),
        "Help: Document · Filter: Entry"
    );
    assert_eq!(restored.rows[2].spans, *first_binding);
    assert_eq!(restored.rows[selected].spans, before.rows[selected].spans);
    send(&mut editor, "G");
    assert!(
        frame(&editor)
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| { span.style == "selection" && span.text.trim() == "q" })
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
fn a_ctrl_prefix_requires_the_declared_following_keys() {
    let mut registry = commands();
    registry.keymap.map(
        "global",
        "normal",
        vec!["C-x".into(), "p".into(), "a".into()],
        Some("al".into()),
    );
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    assert!(matches!(send(&mut editor, "C-x"), ClientInput::Consumed));
    assert!(matches!(
        send(&mut editor, "C-p"),
        ClientInput::CancelledKeySequence
    ));
    for key in ["C-x", "p"] {
        assert!(matches!(send(&mut editor, key), ClientInput::Consumed));
    }
    assert!(
        frame(&editor)
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains("Align selected lines"))
    );
    assert!(matches!(
        send(&mut editor, "a"),
        ClientInput::Command(CommandInvocation { name, .. }) if name == "custom.align"
    ));
}

#[test]
fn key_hints_show_each_group_once_until_its_prefix_is_entered() {
    let mut registry = commands();
    registry.keymap.map_sequence(
        "text",
        "normal",
        zess_plugin::KeySequence::from(vec!["space".into(), "h".into(), "a".into()])
            .hide_in_which_key(true),
        Some("custom.align".into()),
        None,
    );
    for key in ["a", "g"] {
        registry.keymap.map(
            "text",
            "normal",
            vec!["space".into(), "g".into(), key.into()],
            Some(format!("git.{key}")),
        );
    }
    let mut catalog = registry.binding_catalog();
    catalog.status.view_options.insert(
        "help".into(),
        serde_json::json!({"key-groups": {"space g": "Git"}}),
    );
    let mut editor = ClientEditor::default();
    let hints = |editor: &ClientEditor| {
        frame(editor)
            .rows
            .into_iter()
            .flat_map(|row| row.spans)
            .filter(|span| span.style == "popup")
            .map(|span| span.text.trim().to_owned())
            .collect::<Vec<_>>()
    };
    editor.set_catalog(catalog.clone(), editor.identities.clone());
    send(&mut editor, " ");
    assert_eq!(hints(&editor), ["a  Align selected lines", "g  Git"]);
    send(&mut editor, "g");
    assert_eq!(hints(&editor), ["a  git.a", "g  git.g"]);

    catalog.which_key.expand_groups = true;
    editor.set_catalog(catalog, editor.identities.clone());
    send(&mut editor, " ");
    assert_eq!(
        hints(&editor),
        ["a    Align selected lines", "g a  git.a", "g g  git.g"]
    );
    send(&mut editor, "h");
    assert!(hints(&editor).is_empty());
    let ClientInput::Command(command) = send(&mut editor, "a") else {
        panic!("the hidden binding must still run")
    };
    assert_eq!(command.name, "custom.align");
}

#[test]
fn a_chord_runs_without_opening_a_menu_when_key_hints_are_off() {
    let mut editor = ClientEditor::default();
    let mut catalog = commands().binding_catalog();
    catalog.which_key.enabled = false;
    editor.set_catalog(catalog, editor.identities.clone());
    assert!(matches!(send(&mut editor, " "), ClientInput::Consumed));
    let frame = frame(&editor);
    assert!(frame.prompt.is_empty());
    assert!(
        frame
            .rows
            .iter()
            .all(|row| row.spans.len() == 1 && row.spans[0].text == "document")
    );
    let ClientInput::Command(CommandInvocation { name, argument }) = send(&mut editor, "a") else {
        panic!("no command")
    };
    assert_eq!(name, "custom.align");
    assert_eq!(argument, None);
}

#[test]
fn a_key_binding_passes_its_argument_like_the_command_prompt() {
    let mut registry = commands();
    registry.keymap.map_with_argument(
        "global",
        "normal",
        vec!["space".into(), "a".into()],
        Some("al".into()),
        Some("1".into()),
    );
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    for keys in [&[" ", "a"][..], &[":", "a", "l", " ", "1", "Enter"]] {
        let (last, prefix) = keys.split_last().unwrap();
        for key in prefix {
            assert!(matches!(send(&mut editor, key), ClientInput::Consumed));
        }
        let ClientInput::Command(CommandInvocation { name, argument }) = send(&mut editor, last)
        else {
            panic!("the binding and prompt should both submit the command")
        };
        assert_eq!(name, "custom.align");
        assert_eq!(argument.as_deref(), Some("1"));
    }
}

#[test]
fn enter_submits_the_highlighted_command_for_a_prefix_or_fuzzy_match() {
    let mut editor = ClientEditor::default();
    editor.set_catalog(commands().binding_catalog(), editor.identities.clone());

    for input in ["arrange-line", "arl"] {
        send(&mut editor, ":");
        assert!(editor.paste(input));
        let highlighted = frame(&editor)
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .filter(|span| span.style.starts_with(zess_ui::SELECTION_STYLE))
            .map(|span| span.text.as_str())
            .collect::<String>();
        assert_eq!(highlighted, "arrange-lines");
        assert!(matches!(
            send(&mut editor, "Enter"),
            ClientInput::Command(CommandInvocation { name, argument })
                if name == "custom.align" && argument.as_deref() == Some("")
        ));
    }
}

#[test]
fn enter_submits_the_command_selected_by_tab() {
    let mut registry = commands();
    registry.register_command(
        "arrange-lines-reversed",
        "Align lines in reverse",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::External(()),
    );
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());

    send(&mut editor, ":");
    assert!(editor.paste("arrange-lines"));
    send(&mut editor, "Tab");
    send(&mut editor, "Tab");
    assert_eq!(frame(&editor).prompt, ":arrange-lines-reversed");
    assert!(matches!(
        send(&mut editor, "Enter"),
        ClientInput::Command(CommandInvocation { name, .. }) if name == "arrange-lines-reversed"
    ));
}

#[test]
fn enter_preserves_a_typed_argument_when_an_argument_completion_is_shown() {
    let mut registry = commands();
    registry.set_command_argument_completions("custom.align", vec!["left".into()]);
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());

    send(&mut editor, ":");
    assert!(editor.paste("al le"));
    assert!(
        frame(&editor).rows[8]
            .spans
            .iter()
            .any(|span| span.style == zess_ui::SELECTION_MATCH_STYLE && span.text == "le")
    );
    assert!(matches!(
        send(&mut editor, "Enter"),
        ClientInput::Command(CommandInvocation { name, argument })
            if name == "custom.align" && argument.as_deref() == Some("le")
    ));
}

#[test]
fn command_completion_submits_the_registered_action_with_its_arguments() {
    let mut editor = ClientEditor::default();
    editor.set_catalog(commands().binding_catalog(), editor.identities.clone());
    for key in [":", "a", "l", "Tab"] {
        assert!(matches!(send(&mut editor, key), ClientInput::Consumed));
    }
    assert_eq!(frame(&editor).prompt, ":arrange-lines");
    assert!(editor.paste(" row\r\n三"));
    assert_eq!(frame(&editor).prompt, ":arrange-lines row 三");
    let ClientInput::Command(CommandInvocation { name, argument }) = send(&mut editor, "Enter")
    else {
        panic!("no command")
    };
    assert_eq!(name, "custom.align");
    assert_eq!(argument.as_deref(), Some("row 三"));
    assert!(!editor.prompt_active());
}

#[test]
fn keyboard_and_mouse_argument_completions_preserve_the_command_alias() {
    let mut registry = commands();
    registry.set_command_argument_completions("custom.align", vec!["left".into(), "right".into()]);
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());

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
    assert_eq!(frame(&editor).prompt, ":al  left");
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
    let ClientInput::Command(CommandInvocation { name, argument }) = send(&mut editor, "Enter")
    else {
        panic!("no command");
    };
    assert_eq!(name, "custom.align");
    assert_eq!(argument.as_deref(), Some("left"));
}

#[test]
fn keyboard_and_mouse_complete_git_options_without_replacing_previous_arguments() {
    let mut registry = commands();
    registry.register_command(
        "git",
        "Run Git",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    for (after, values) in zess_git::mutation::GitCommand::completions() {
        registry.set_command_argument_completions_after("git", after, values);
    }
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());

    assert!(matches!(send(&mut editor, ":"), ClientInput::Consumed));
    assert!(editor.paste("git  commit --a"));
    assert!(matches!(send(&mut editor, "Tab"), ClientInput::Consumed));
    assert_eq!(frame(&editor).prompt, ":git  commit --amend");
    assert!(editor.paste("  --n"));
    assert!(editor.mouse(
        &MouseEvent {
            kind: MouseKind::Press,
            column: 0,
            row: 8,
        },
        60,
        10,
    ));
    assert_eq!(frame(&editor).prompt, ":git  commit --amend  --no-edit");
}

#[test]
fn replacing_the_native_prompt_command_runs_the_registered_script() {
    let mut registry = commands();
    registry.register_action(
        "command-prompt",
        "A custom prompt",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::External(()),
    );
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    let ClientInput::Command(CommandInvocation { name, .. }) = send(&mut editor, ":") else {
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
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.keymap.map(
        "find",
        "prompt",
        vec!["Tab".into()],
        Some("prompt.toggle-regex".into()),
    );
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    editor.open_prompt(
        "find".into(),
        "中".into(),
        &["global".into(), "minibuffer".into(), "find".into()],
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
