use super::*;

fn editor_with_picker(items: &[(&str, &str)]) -> ClientEditor {
    let mut registry = help_registry();
    registry
        .keymap
        .map("global", "prompt", vec!["?".into()], Some("help".into()));
    for (scope, mode, key, command) in [
        ("help", "normal", "q", "help.close"),
        ("global", "prompt", "Backspace", "prompt.delete-backward"),
        ("global", "prompt", "Left", "prompt.complete-left"),
        ("global", "prompt", "Up", "prompt.complete-up"),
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
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), editor.identities.clone());
    editor.open_picker(
        "Actions".into(),
        items
            .iter()
            .map(|&(title, source)| PickerItem {
                title: title.into(),
                category: None,
                source: Some(source.into()),
                preferred: false,
            })
            .collect(),
    );
    editor
}

#[test]
fn editing_a_query_and_returning_from_help_preserves_the_selected_original_index() {
    let mut editor = editor_with_picker(&[
        ("  ", "one"),
        ("提取", "two"),
        ("Rename", "one"),
        ("提取函数", "two"),
    ]);
    assert_eq!(editor.picker_selection(), Some(1));
    editor.paste("提字取");
    assert_eq!(editor.picker_selection(), None);
    assert!(matches!(send(&mut editor, "Enter"), ClientInput::Consumed));
    assert_eq!(frame(&editor).rows[1].spans[0].text.trim(), "No matches");

    send(&mut editor, "Left");
    send(&mut editor, "Backspace");
    assert_eq!(editor.prompt_text(), "提取");
    assert_eq!(editor.picker_selection(), Some(1));
    send(&mut editor, "Up");
    assert_eq!(editor.picker_selection(), Some(3));
    send(&mut editor, "?");
    assert!(editor.help_focused());
    assert!(!editor.picker_active());
    send(&mut editor, "q");
    assert_eq!(editor.prompt_text(), "提取");
    assert_eq!(editor.picker_selection(), Some(3));
    assert!(matches!(
        send(&mut editor, "Enter"),
        ClientInput::Prompt(PromptEvent::Submit)
    ));
}

#[test]
fn invalid_queries_cannot_confirm_the_last_matching_item() {
    let mut editor = editor_with_picker(&[("Rename", "one"), ("Inline", "two")]);
    send(&mut editor, "A-r");
    editor.paste("^in");
    assert_eq!(editor.picker_selection(), Some(1));
    send(&mut editor, "[");
    send(&mut editor, "Tab");
    assert_eq!(editor.picker_selection(), None);
    assert!(matches!(send(&mut editor, "Enter"), ClientInput::Consumed));
    assert!(matches!(
        send(&mut editor, "Esc"),
        ClientInput::Prompt(PromptEvent::Cancel)
    ));
    editor.close_external_prompt();
    assert!(!editor.prompt_active());
}

#[test]
fn clicking_a_wrapped_source_match_confirms_the_original_item_but_blank_rows_do_nothing() {
    let mut editor = editor_with_picker(&[
        ("Inline", "one"),
        ("Inline", "two"),
        ("完成\x1b[0mmore", "two"),
    ]);
    editor.paste("TWO");
    let narrow = frame_at_width(&editor, 10);
    let text = |row: usize| narrow.rows[row].spans[0].text.trim_end();
    assert_eq!(text(1), "Inline · t");
    assert_eq!(text(2), "  wo");
    assert_eq!(text(3), "完成\\x1b[0");
    assert_eq!(text(4), "  mmore ·");
    assert_eq!(text(5), "  two");
    let click = |editor: &mut ClientEditor, kind, row| {
        editor.picker_mouse(
            &MouseEvent {
                kind,
                column: 2,
                row,
            },
            10,
            10,
            3,
        )
    };
    assert!(click(&mut editor, MouseKind::DoubleClick, 6).is_none());
    assert_eq!(editor.picker_selection(), Some(1));
    assert!(click(&mut editor, MouseKind::Press, 4).is_none());
    assert_eq!(editor.picker_selection(), Some(2));
    assert!(matches!(
        click(&mut editor, MouseKind::DoubleClick, 5),
        Some(PromptEvent::Submit)
    ));
    assert_eq!(editor.picker_selection(), Some(2));
    editor.paste("x");
    assert!(click(&mut editor, MouseKind::DoubleClick, 1).is_none());
}

#[test]
fn scrolling_reveals_the_end_of_an_oversized_item_and_navigation_still_moves_by_item() {
    let title = format!("{}end", "界".repeat(58));
    let mut editor = editor_with_picker(&[(&title, "one"), ("Next", "one")]);
    let scroll = MouseEvent {
        kind: MouseKind::ScrollDown,
        column: 0,
        row: 1,
    };
    assert!(editor.picker_mouse(&scroll, 8, 10, 100).is_none());
    let narrow = frame_at_width(&editor, 8);
    assert_eq!(narrow.rows[7].spans[0].text.trim(), "end");
    assert_eq!(narrow.rows[8].spans[0].text.trim(), "Next");
    assert_eq!(editor.picker_selection(), Some(0));
    send(&mut editor, "Tab");
    assert_eq!(editor.picker_selection(), Some(1));
    assert_eq!(
        frame(&editor).rows[4].spans[0].style,
        zess_ui::SELECTION_STYLE
    );
}

#[test]
fn replacing_the_prompt_target_in_help_discards_only_suspended_external_input() {
    for command in [false, true] {
        let mut editor = editor_with_picker(&[("Inline", "one")]);
        if command {
            editor.close_external_prompt();
            send(&mut editor, ":");
            editor.paste("arrange");
        }
        send(&mut editor, "?");
        assert!(editor.help_focused());
        editor.open_prompt("search".into(), String::new(), &["global".into()], None);
        assert!(matches!(
            send(&mut editor, "Esc"),
            ClientInput::Prompt(PromptEvent::Cancel)
        ));
        editor.reset_input();
        send(&mut editor, "q");
        assert!(!editor.help_focused());
        if command {
            assert!(editor.command_prompt_active());
            assert_eq!(editor.prompt_text(), "arrange");
        } else {
            assert!(!editor.prompt_active());
        }
    }
}
