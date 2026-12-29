use super::*;

#[test]
fn command_count_applies_to_text_movement_and_is_consumed() {
    let mut buffer = TextBuffer::new("abcdefgh");
    buffer.push_command_count(1, 0);
    assert_eq!(buffer.view(1).command_count().value(), None);
    buffer.push_command_count(1, 3);
    assert_eq!(buffer.view(1).command_count().to_string(), "3");

    buffer.execute(1, TextCommand::MoveRight).unwrap();
    assert_eq!(buffer.view(1).cursor(), (0, 3));
    assert_eq!(buffer.view(1).command_count().value(), None);
}

#[test]
fn paragraph_motion_counts_boundaries_and_extends_the_anchor_in_select_mode() {
    let mut buffer = TextBuffer::new("one\n\ntwo\n\nthree\n");
    buffer.push_command_count(1, 2);
    buffer.execute(1, TextCommand::GotoNextParagraph).unwrap();
    assert_eq!(buffer.view(1).selection().primary(), Range::new(0, 10));
    assert_eq!(buffer.view(1).text_mode(), TextMode::Normal);
    assert!(buffer.view(1).command_count().is_empty());

    buffer.goto_line(1, 2);
    buffer.execute(1, TextCommand::SelectMode).unwrap();
    buffer
        .execute(1, TextCommand::GotoPreviousParagraph)
        .unwrap();
    assert_eq!(buffer.view(1).selection().primary(), Range::new(6, 0));
    assert_eq!(buffer.view(1).text_mode(), TextMode::Select);
}

#[test]
fn adding_newlines_uses_each_selected_line_range_and_preserves_selection_mode() {
    for (command, expected_text, expected_ranges) in [
        (
            TextCommand::AddNewlineAbove,
            "\r\n\r\n  aa\r\n  bb\r\n\r\n\r\n  cc",
            [Range::new(6, 14), Range::new(22, 23)],
        ),
        (
            TextCommand::AddNewlineBelow,
            "  aa\r\n  bb\r\n\r\n\r\n  cc\r\n\r\n",
            [Range::new(2, 10), Range::new(18, 19)],
        ),
    ] {
        let mut buffer = TextBuffer::new("  aa\r\n  bb\r\n  cc");
        buffer.set_selections(
            1,
            &[
                Cursor {
                    row: 1,
                    column: 3,
                    anchor_row: 0,
                    anchor_column: 2,
                },
                Cursor {
                    row: 2,
                    column: 2,
                    anchor_row: 2,
                    anchor_column: 2,
                },
            ],
            1,
        );
        buffer.execute(1, TextCommand::SelectMode).unwrap();
        buffer.push_command_count(1, 2);
        let effect = buffer.execute(1, command).unwrap();
        assert!(effect.changed);
        assert_eq!(buffer.text(), expected_text);
        assert_eq!(buffer.view(1).selection().ranges(), expected_ranges);
        assert_eq!(buffer.view(1).selection().primary_index(), 1);
        assert_eq!(buffer.view(1).text_mode(), TextMode::Select);
        assert!(buffer.view(1).command_count().is_empty());
    }
}

#[test]
fn adding_newlines_to_a_readonly_buffer_leaves_its_text_and_selections_intact() {
    let mut buffer = TextBuffer::new("a\nb");
    buffer.execute(1, TextCommand::SelectAll).unwrap();
    let selection = buffer.view(1).selection().clone();
    buffer.set_readonly(true);

    for command in [TextCommand::AddNewlineAbove, TextCommand::AddNewlineBelow] {
        let effect = buffer.execute(1, command).unwrap();
        assert!(!effect.changed);
        assert_eq!(effect.message.as_deref(), Some("buffer is read-only"));
        assert_eq!(buffer.text(), "a\nb");
        assert_eq!(buffer.view(1).selection(), &selection);
    }
}

#[test]
fn surround_and_comment_operations_use_the_current_selection() {
    let mut buffer = TextBuffer::new_with_path("one\ntwo\n", Path::new("test.rs"));
    buffer.execute_command(1, "select-lines").unwrap();
    buffer.execute_command(1, "toggle-comments").unwrap();
    assert_eq!(buffer.text(), "// one\ntwo\n");
    buffer.execute_command(1, "toggle-comments").unwrap();
    assert_eq!(buffer.text(), "one\ntwo\n");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "surround-add").unwrap();
    buffer.input_text(1, "(").unwrap();
    assert_eq!(buffer.text(), "(one\ntwo\n)");
    buffer.execute_command(1, "collapse-selection").unwrap();
    buffer.execute_command(1, "move-left").unwrap();
    buffer.execute_command(1, "surround-replace").unwrap();
    buffer.input_text(1, "(").unwrap();
    buffer.input_text(1, "[").unwrap();
    assert_eq!(buffer.text(), "[one\ntwo\n]");
    buffer.execute_command(1, "surround-delete").unwrap();
    buffer.input_text(1, "[").unwrap();
    assert_eq!(buffer.text(), "one\ntwo\n");
}

#[test]
fn toggling_rust_documentation_comments_removes_the_complete_token() {
    let mut buffer = TextBuffer::new_with_path("/// docs\n", Path::new("test.rs"));
    buffer.execute_command(1, "select-lines").unwrap();
    buffer.execute_command(1, "toggle-comments").unwrap();
    assert_eq!(buffer.text(), "docs\n");
}

#[test]
fn joining_multiple_selections_is_one_undoable_edit() {
    let original = "one\r\n  two\r\nthree\r\n four";
    let mut buffer = TextBuffer::new(original);
    buffer.ensure_view(1);
    buffer.views.get_mut(&1).unwrap().selection = Selection::new(
        SmallVec::from_vec(vec![Range::new(0, 1), Range::new(12, 13)]),
        1,
    );
    let selection = buffer.views[&1].selection.clone();

    assert!(buffer.execute_command(1, "join").unwrap().changed);
    assert_eq!(buffer.text(), "one two\r\nthree four");
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), original);
    assert_eq!(buffer.views[&1].selection.ranges(), selection.ranges());
    assert_eq!(buffer.views[&1].selection.primary_index(), 1);
    buffer.execute_command(1, "redo").unwrap();
    assert_eq!(buffer.text(), "one two\r\nthree four");
}

#[test]
fn joining_lines_uses_selection_bounds_and_ignores_the_count_like_helix() {
    let mut buffer = TextBuffer::new("one\n two\n three\n four");
    buffer.execute_command(1, "count-3").unwrap();
    buffer.execute_command(1, "join").unwrap();
    assert_eq!(buffer.text(), "one two\n three\n four");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "join").unwrap();
    assert_eq!(buffer.text(), "one two three four");
}

#[test]
fn joining_and_selecting_spaces_skips_blank_joined_lines() {
    let mut buffer = TextBuffer::new("one\n  \ntwo\n three");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "join-select-space").unwrap();
    assert_eq!(buffer.text(), "one two three");
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[Range::new(3, 4), Range::new(7, 8)]
    );
}

#[test]
fn joining_rust_comments_removes_matching_comment_leaders() {
    let mut buffer = TextBuffer::new_with_path(
        "/// one\n /// two\n // three\n // four",
        Path::new("sample.rs"),
    );
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "join").unwrap();
    assert_eq!(buffer.text(), "/// one two // three four");
}

#[test]
fn changing_language_clamps_scroll_to_the_new_tab_width() {
    let mut buffer = TextBuffer::new_with_path("\tx", Path::new("example.rs"));
    buffer.render(1, 2, 1, false);
    buffer.scroll_view(1, 20, 0);
    buffer.set_language(Some("scheme")).unwrap();
    assert_eq!(rendered_text(&buffer.render(1, 2, 1, false)), " x");
}

#[test]
fn indentation_changes_each_selected_line_once_and_respects_the_count() {
    let mut buffer = TextBuffer::new("a b\n\n  c\n\td");
    buffer.ensure_view(1);
    buffer.views.get_mut(&1).unwrap().selection = Selection::new(
        SmallVec::from_vec(vec![Range::new(0, 1), Range::new(2, 3), Range::new(5, 11)]),
        0,
    );
    buffer.execute_command(1, "count-2").unwrap();
    buffer.execute_command(1, "indent").unwrap();
    assert_eq!(buffer.text(), "        a b\n\n        c\n       \td");
    buffer.execute_command(1, "count-2").unwrap();
    buffer.execute_command(1, "unindent").unwrap();
    assert_eq!(buffer.text(), "a b\n\nc\nd");
}

#[test]
fn case_conversion_handles_unicode_expansion_and_undo() {
    let mut buffer = TextBuffer::new("aß中");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "uppercase").unwrap();
    assert_eq!(buffer.text(), "ASS中");
    buffer.execute_command(1, "undo").unwrap();
    assert_eq!(buffer.text(), "aß中");
    buffer.execute_command(1, "switch-case").unwrap();
    assert_eq!(buffer.text(), "ASS中");
    buffer.execute_command(1, "lowercase").unwrap();
    assert_eq!(buffer.text(), "ass中");
}

#[test]
fn splitting_selections_on_newlines_preserves_line_contents() {
    let mut buffer = TextBuffer::new("ab\r\ncd\nef");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "split-lines").unwrap();
    assert_eq!(
        buffer.views[&1]
            .selection
            .fragments(buffer.rope.slice(..))
            .collect::<Vec<_>>(),
        ["ab", "cd", "ef"]
    );
}

#[test]
fn flipping_selections_swaps_the_anchor_and_cursor() {
    let mut buffer = TextBuffer::new("abc");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "flip-selections").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(3, 0)]);
}

#[test]
fn bracket_matching_extends_selections_in_select_mode() {
    let mut buffer = TextBuffer::new("(a(b)c)");
    buffer.execute_command(1, "match-brackets").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(6, 7)]);
    buffer.execute_command(1, "select-mode").unwrap();
    buffer.execute_command(1, "match-brackets").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(7, 0)]);
}

#[test]
fn editing_commands_leave_select_mode_so_subsequent_movement_does_not_extend() {
    for command in [
        "delete",
        "delete-without-yank",
        "yank",
        "yank-to-clipboard",
        "paste-before",
        "paste-after",
        "replace-with-yank",
        "indent",
        "unindent",
        "switch-case",
        "lowercase",
        "uppercase",
    ] {
        let mut buffer = TextBuffer::new("ab cd");
        buffer.execute_command(1, "yank").unwrap();
        buffer.execute_command(1, "select-all").unwrap();
        buffer.execute_command(1, "select-mode").unwrap();
        buffer.execute_command(1, command).unwrap();
        assert_eq!(buffer.view(1).mode(), "normal", "{command}");
        buffer.execute_command(1, "move-left").unwrap();
        assert!(buffer.views[&1].selection.primary().len() <= 1, "{command}");
    }
}

#[test]
fn joining_a_readonly_buffer_keeps_its_text_and_selections() {
    let mut buffer = TextBuffer::new("a\n b");
    buffer.execute_command(1, "select-all").unwrap();
    let selection = buffer.views[&1].selection.clone();
    buffer.set_readonly(true);
    let effect = buffer.execute_command(1, "join").unwrap();
    assert!(!effect.changed);
    assert_eq!(effect.message.as_deref(), Some("buffer is read-only"));
    assert_eq!(buffer.text(), "a\n b");
    assert_eq!(buffer.views[&1].selection.ranges(), selection.ranges());
}

#[test]
fn changing_whole_lines_keeps_the_following_line_separate_and_inherits_its_indentation() {
    for command in ["change", "change-without-yank"] {
        let mut buffer = TextBuffer::new("one\n  two\n");
        buffer.execute_command(1, "select-lines").unwrap();
        buffer.execute_command(1, command).unwrap();
        buffer.input_text(1, "X").unwrap();
        buffer.execute_command(1, "escape").unwrap();
        assert_eq!(buffer.text(), "  X\n  two\n", "{command}");
        buffer.execute_command(1, "undo").unwrap();
        assert_eq!(buffer.text(), "one\n  two\n", "{command}");
    }
}

#[test]
fn pending_commands_explain_the_expected_input_and_allow_escape_to_cancel() {
    for (command, label) in [
        ("select-register", "Register: type a name"),
        ("find-forward", "Find forward: type a character"),
        ("find-backward", "Find backward: type a character"),
        ("till-forward", "Till forward: type a character"),
        ("till-backward", "Till backward: type a character"),
        ("replace-character", "Replace: type a character"),
        ("textobject-inside", "Inside: type a text object"),
        ("textobject-around", "Around: type a text object"),
        ("surround-add", "Add surround: type a delimiter"),
        (
            "surround-replace",
            "Replace surround: type the old delimiter",
        ),
        ("surround-delete", "Delete surround: type a delimiter"),
    ] {
        let mut buffer = TextBuffer::new("(alpha beta)");
        buffer.execute_command(1, "select-mode").unwrap();
        buffer.execute_command(1, "count-2").unwrap();
        buffer.execute_command(1, command).unwrap();
        assert!(buffer.has_pending_input(1), "{command}");
        assert_eq!(
            buffer.pending_input(1),
            format!("{label} · [Esc] to cancel"),
            "{command}"
        );
        buffer.input_text(1, "Esc").unwrap();
        assert!(!buffer.has_pending_input(1), "{command}");
        assert!(buffer.pending_input(1).is_empty(), "{command}");
        assert!(buffer.view(1).command_count().is_empty(), "{command}");
        assert_eq!(buffer.view(1).mode(), "select", "{command}");
        assert_eq!(buffer.text(), "(alpha beta)", "{command}");
        assert_eq!(
            buffer.views[&1].selection.ranges(),
            &[Range::new(0, 1)],
            "{command}"
        );
    }
}

#[test]
fn replacing_a_surround_explains_when_to_enter_the_new_delimiter() {
    let mut buffer = TextBuffer::new("(alpha)");
    buffer.execute_command(1, "move-right").unwrap();
    buffer.execute_command(1, "surround-replace").unwrap();
    buffer.input_text(1, "(").unwrap();
    assert_eq!(
        buffer.pending_input(1),
        "Replace surround: type the new delimiter · [Esc] to cancel"
    );
    buffer.input_text(1, "Esc").unwrap();
    assert!(buffer.pending_input(1).is_empty());
    assert_eq!(buffer.text(), "(alpha)");
}

#[test]
fn selecting_lines_extends_in_the_requested_direction() {
    let mut buffer = TextBuffer::new("a\nb\nc\nd");
    buffer.execute_command(1, "move-down").unwrap();
    buffer.execute_command(1, "select-lines-above").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(4, 2)]);
    buffer.execute_command(1, "select-lines-above").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(4, 0)]);
    buffer.execute_command(1, "extend-lines").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(4, 0)]);
    buffer.execute_command(1, "select-lines").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 6)]);
}

#[test]
fn replacing_readonly_text_cancels_pattern_previews_before_remapping_selections() {
    let mut buffer = TextBuffer::new("one two three");
    buffer.set_readonly(true);
    buffer.execute(1, TextCommand::SelectAll).unwrap();
    buffer.execute(1, TextCommand::SelectRegex).unwrap();
    buffer
        .preview_prompt(1, TextPromptKind::Select, "three")
        .unwrap();
    buffer.replace_readonly("one two three").unwrap();
    assert_eq!(buffer.pending_prompt(1), Some(TextPromptKind::Select));
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(8, 13)]);

    buffer.replace_readonly("x").unwrap();
    assert_eq!(buffer.pending_prompt(1), None);
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 1)]);
    buffer
        .preview_prompt(1, TextPromptKind::Select, "x")
        .unwrap();
    let error = buffer
        .submit_prompt(1, TextPromptKind::Select, "x")
        .unwrap_err();
    assert_eq!(error.to_string(), "text prompt is no longer active");
    buffer.execute(1, TextCommand::Escape).unwrap();
    assert_eq!(rendered_text(&buffer.render(1, 40, 2, true)), "x");
    assert_eq!(buffer.view(1).cursor(), (0, 0));
}

#[test]
fn edits_in_another_view_restore_and_map_the_original_pattern_selection() {
    let mut buffer = TextBuffer::new("one two three");
    buffer.execute(1, TextCommand::SelectAll).unwrap();
    buffer.execute(1, TextCommand::SelectRegex).unwrap();
    buffer
        .preview_prompt(1, TextPromptKind::Select, "three")
        .unwrap();
    buffer.execute(2, TextCommand::SelectMode).unwrap();
    buffer.execute(2, TextCommand::Count3).unwrap();
    buffer.execute(2, TextCommand::MoveRight).unwrap();
    buffer.execute(2, TextCommand::Delete).unwrap();

    assert_eq!(buffer.text(), "two three");
    assert!(!buffer.has_pending_input(1));
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 9)]);
    buffer
        .preview_prompt(1, TextPromptKind::Select, "two")
        .unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 9)]);
    buffer.cancel_pending_command(1);
    assert_eq!(rendered_text(&buffer.render(1, 40, 2, true)), "two three");
}

#[test]
fn replacing_readonly_text_removes_word_jump_labels_and_targets() {
    let mut buffer = TextBuffer::new("alpha beta gamma");
    buffer.set_readonly(true);
    buffer.render(1, 40, 2, true);
    buffer.execute(1, TextCommand::GotoWord).unwrap();
    assert!(buffer.has_pending_input(1));
    buffer.replace_readonly("x").unwrap();
    assert!(!buffer.has_pending_input(1));
    buffer.input_text(1, "a").unwrap();
    buffer.input_text(1, "a").unwrap();
    assert_eq!(rendered_text(&buffer.render(1, 40, 2, true)), "x");
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 1)]);
}

#[test]
fn edits_in_another_view_cancel_pending_surround_replacement() {
    let mut buffer = TextBuffer::new("(alpha) beta");
    buffer.execute(1, TextCommand::SurroundReplace).unwrap();
    buffer.input_text(1, "(").unwrap();
    assert!(buffer.has_pending_input(1));
    buffer.execute(2, TextCommand::SelectAll).unwrap();
    buffer.execute(2, TextCommand::Delete).unwrap();
    assert!(!buffer.has_pending_input(1));
    buffer.input_text(1, "[").unwrap();
    assert_eq!(buffer.text(), "");
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::point(0)]);
    assert_eq!(rendered_text(&buffer.render(1, 40, 2, true)), "");
}

#[test]
fn using_enter_as_a_replacement_character_preserves_crlf() {
    let mut buffer = TextBuffer::new("first\r\nsecond\r\n");
    buffer.execute(1, TextCommand::ReplaceCharacter).unwrap();
    buffer.input_event(1, TextInput::Enter).unwrap();
    assert_eq!(buffer.text(), "\r\nirst\r\nsecond\r\n");
}

#[test]
fn surrounding_with_crlf_keeps_both_line_endings_in_the_selection() {
    let mut buffer = TextBuffer::new("first\r\nsecond\r\n");
    buffer.execute(1, TextCommand::SurroundAdd).unwrap();
    buffer.input_event(1, TextInput::Enter).unwrap();
    let selection = buffer.view(1).selection().primary();
    assert_eq!(selection.fragment(buffer.rope.slice(..)), "\r\nf\r\n");
}

#[test]
fn searches_follow_smart_case_and_crlf_line_anchors() {
    for (pattern, expected) in [
        ("^alpha$", Range::new(8, 13)),
        ("^Alpha$", Range::new(15, 20)),
    ] {
        let mut buffer = TextBuffer::new("prefix\r\nALPHA\r\nAlpha\r\nalpha\r\n");
        buffer.execute_command(1, "search-forward").unwrap();
        buffer
            .submit_prompt(1, TextPromptKind::SearchForward, pattern)
            .unwrap();
        assert_eq!(buffer.views[&1].selection.ranges(), &[expected]);
    }
}

#[test]
fn searches_start_outside_the_primary_range_and_preserve_its_direction() {
    for (selection, prompt, expected) in [
        (
            Range::new(8, 0),
            TextPromptKind::SearchForward,
            Range::new(17, 13),
        ),
        (
            Range::new(0, 8),
            TextPromptKind::SearchBackward,
            Range::new(13, 17),
        ),
    ] {
        let mut buffer = TextBuffer::new("red blue red blue");
        buffer.ensure_view(1);
        buffer.views.get_mut(&1).unwrap().selection =
            Selection::single(selection.anchor, selection.head);
        let command = if prompt == TextPromptKind::SearchForward {
            "search-forward"
        } else {
            "search-backward"
        };
        buffer.execute_command(1, command).unwrap();
        buffer.submit_prompt(1, prompt, "blue").unwrap();
        assert_eq!(buffer.views[&1].selection.ranges(), &[expected]);
    }
}
