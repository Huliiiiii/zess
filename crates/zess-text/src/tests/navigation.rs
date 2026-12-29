use super::*;

#[test]
fn word_jump_prompts_show_which_label_letter_is_still_needed() {
    let mut buffer = TextBuffer::new("alpha beta");
    buffer.render(1, 40, 2, true);
    buffer.execute_command(1, "goto-word").unwrap();
    assert_eq!(
        buffer.pending_input(1),
        "Goto word: type a two-letter label · [Esc] to cancel"
    );
    buffer.input_text(1, "a").unwrap();
    assert_eq!(
        buffer.pending_input(1),
        "Goto word: a_ (type the second letter) · [Esc] to cancel"
    );
    buffer.input_text(1, "a").unwrap();
    assert!(buffer.pending_input(1).is_empty());
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(6, 10)]);
}

#[test]
fn selection_pattern_previews_always_start_from_the_original_selection() {
    let mut buffer = TextBuffer::new("red blue red");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "select-regex").unwrap();
    buffer
        .preview_prompt(1, TextPromptKind::Select, "red")
        .unwrap();
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[Range::new(0, 3), Range::new(9, 12)]
    );
    buffer
        .preview_prompt(1, TextPromptKind::Select, "blue")
        .unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(4, 8)]);
    buffer
        .submit_prompt(1, TextPromptKind::Select, "red|blue")
        .unwrap();
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[Range::new(0, 3), Range::new(4, 8), Range::new(9, 12)]
    );
    assert!(!buffer.has_pending_input(1));
    assert_eq!(buffer.text(), "red blue red");
}

#[test]
fn cancelling_selection_patterns_restores_the_original_selection_and_mode() {
    let mut buffer = TextBuffer::new("red blue red");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "select-mode").unwrap();
    buffer.execute_command(1, "select-regex").unwrap();
    buffer.input_text(1, "r").unwrap();
    assert_eq!(buffer.view(1).selection_count(), 2);
    buffer.input_text(1, "Esc").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 12)]);
    assert_eq!(buffer.view(1).mode(), "select");
    assert!(!buffer.has_pending_input(1));
}

#[test]
fn invalid_or_unmatched_selection_patterns_keep_the_original_selection() {
    let mut buffer = TextBuffer::new("red blue red");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "select-regex").unwrap();
    for pattern in ["[", "missing", ""] {
        buffer
            .preview_prompt(1, TextPromptKind::Select, "red")
            .unwrap();
        buffer
            .preview_prompt(1, TextPromptKind::Select, pattern)
            .unwrap();
        assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 12)]);
    }
    buffer
        .preview_prompt(1, TextPromptKind::Select, "blue")
        .unwrap();
    let error = buffer
        .submit_prompt(1, TextPromptKind::Select, "missing")
        .unwrap_err();
    assert_eq!(error.to_string(), "nothing selected");
    assert_eq!(buffer.view(1).cursor(), (0, 11));
    assert!(buffer.has_pending_input(1));
    buffer
        .submit_prompt(1, TextPromptKind::Select, "blue")
        .unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(4, 8)]);
}

#[test]
fn selection_patterns_use_document_boundaries_instead_of_selection_boundaries() {
    let mut buffer = TextBuffer::new("prefix\nalpha\nsuffix");
    buffer.execute_command(1, "move-down").unwrap();
    buffer.execute_command(1, "select-lines").unwrap();
    buffer.execute_command(1, "select-regex").unwrap();
    buffer
        .submit_prompt(1, TextPromptKind::Select, "^|$")
        .unwrap();
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[Range::new(7, 8), Range::new(12, 13)]
    );

    let mut buffer = TextBuffer::new("foobar");
    buffer.execute_command(1, "count-3").unwrap();
    buffer.execute_command(1, "move-right").unwrap();
    buffer.execute_command(1, "select-regex").unwrap();
    let error = buffer
        .submit_prompt(1, TextPromptKind::Select, r"\b")
        .unwrap_err();
    assert_eq!(error.to_string(), "nothing selected");
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(3, 4)]);
}

#[test]
fn selection_patterns_follow_helix_smart_case_and_crlf_line_anchors() {
    let mut buffer = TextBuffer::new("Alpha\r\nalpha\r\n");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "select-regex").unwrap();
    buffer
        .preview_prompt(1, TextPromptKind::Select, "^alpha$")
        .unwrap();
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[Range::new(0, 5), Range::new(7, 12)]
    );
    buffer
        .submit_prompt(1, TextPromptKind::Select, "^Alpha$")
        .unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 5)]);
}

#[test]
fn splitting_patterns_preserve_empty_fragments_as_block_cursors() {
    let mut buffer = TextBuffer::new(",a,,b,");
    buffer.execute_command(1, "select-all").unwrap();
    buffer.execute_command(1, "split-regex").unwrap();
    buffer
        .preview_prompt(1, TextPromptKind::Split, "a")
        .unwrap();
    buffer.submit_prompt(1, TextPromptKind::Split, ",").unwrap();
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[
            Range::new(0, 1),
            Range::new(1, 2),
            Range::new(3, 4),
            Range::new(4, 5),
        ]
    );
}

#[test]
fn word_jump_labels_choose_nearby_words_in_both_directions() {
    let mut buffer = TextBuffer::new("alpha beta gamma");
    buffer
        .execute_command(1, "move-word-start-forward")
        .unwrap();
    buffer.render(1, 40, 2, true);
    buffer.execute_command(1, "goto-word").unwrap();
    let rendered = buffer.render(1, 40, 2, true);
    assert_eq!(rendered_text(&rendered), "abpha aata acmma");
    assert!(
        rendered.rows[0]
            .spans
            .iter()
            .any(|span| span.style == "ui.virtual.jump-label")
    );
    buffer.input_text(1, "a").unwrap();
    assert!(buffer.has_pending_input(1));
    buffer.input_text(1, "b").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 5)]);
    assert!(!buffer.has_pending_input(1));
    assert_eq!(
        rendered_text(&buffer.render(1, 40, 2, true)),
        "alpha beta gamma"
    );
    assert_eq!(buffer.text(), "alpha beta gamma");
}

#[test]
fn word_jump_skips_hidden_source_lines_and_requests_reveal_in_the_projection() {
    let mut buffer = TextBuffer::new("alpha\nhidden\nomega");
    buffer.goto_line(1, 1);
    buffer.render_projected(1, 40, vec![0..1, 2..3], true, None);
    buffer.execute_command(1, "goto-word").unwrap();
    let rendered = buffer.render_projected(1, 40, vec![0..1, 2..3], true, None);
    assert_eq!(rendered_text(&rendered), "abpha\naaega");

    for key in ["a", "a"] {
        buffer.input_text(1, key).unwrap();
    }
    assert_eq!(buffer.selections(1)[0].row, 2);
    assert!(buffer.view(1).jump_pending());
}

#[test]
fn word_jumps_extend_the_primary_selection_in_select_mode() {
    let mut buffer = TextBuffer::new("alpha beta gamma");
    buffer
        .execute_command(1, "move-word-start-forward")
        .unwrap();
    buffer.execute_command(1, "select-mode").unwrap();
    buffer.render(1, 40, 2, true);
    buffer.execute_command(1, "goto-word").unwrap();
    buffer.input_text(1, "a").unwrap();
    buffer.input_text(1, "c").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 16)]);
    assert_eq!(buffer.view(1).mode(), "select");
}

#[test]
fn word_jump_cancellation_restores_text_without_moving_the_selection() {
    for keys in [["Esc", ""], ["z", ""], ["a", "z"], ["a", "Esc"]] {
        let mut buffer = TextBuffer::new("alpha beta");
        buffer.render(1, 40, 2, true);
        buffer.execute_command(1, "goto-word").unwrap();
        for key in keys.into_iter().filter(|key| !key.is_empty()) {
            buffer.input_text(1, key).unwrap();
        }
        assert!(!buffer.has_pending_input(1));
        assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(0, 1)]);
        assert_eq!(rendered_text(&buffer.render(1, 40, 2, true)), "alpha beta");
    }
}

#[test]
fn word_jump_labels_only_cover_visible_words_with_multiple_graphemes() {
    let mut buffer = TextBuffer::new("alpha\nbeta a == γδ\ngamma");
    buffer.render(1, 40, 1, true);
    buffer.scroll_view(1, 0, 1);
    buffer.render(1, 40, 1, true);
    buffer.execute_command(1, "goto-word").unwrap();
    assert_eq!(
        rendered_text(&buffer.render(1, 40, 1, true)),
        "aata a == ab"
    );
    buffer.input_text(1, "a").unwrap();
    buffer.input_text(1, "b").unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(16, 18)]);
}

#[test]
fn custom_text_modes_keep_their_names_and_use_normal_movement() {
    let mut buffer = TextBuffer::new("ab");
    buffer.set_mode(1, "navigate/自定义").unwrap();
    assert_eq!(buffer.view(1).mode(), "navigate/自定义");
    assert_eq!(
        buffer.view(1).text_mode(),
        TextMode::Custom("navigate/自定义".into())
    );
    buffer.execute(1, TextCommand::MoveRight).unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(1, 2)]);
    assert_eq!(buffer.view(1).mode(), "navigate/自定义");

    buffer.set_text_mode(1, TextMode::Insert).unwrap();
    buffer.input_text(1, "X").unwrap();
    buffer.set_mode(1, "navigate/自定义").unwrap();
    assert_eq!(buffer.text(), "aXb");
    assert_eq!(buffer.view(1).mode(), "navigate/自定义");
    buffer.execute(1, TextCommand::Undo).unwrap();
    assert_eq!(buffer.text(), "ab");
}

#[test]
fn search_previews_and_submission_use_the_original_selection() {
    let mut buffer = TextBuffer::new("red blue red blue");
    buffer.execute_command(1, "search-forward").unwrap();
    buffer
        .preview_prompt(1, TextPromptKind::SearchForward, "blue")
        .unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(4, 8)]);
    buffer
        .preview_prompt(1, TextPromptKind::SearchForward, "red")
        .unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(9, 12)]);
    buffer
        .submit_prompt(1, TextPromptKind::SearchForward, "blue")
        .unwrap();
    assert_eq!(buffer.views[&1].selection.ranges(), &[Range::new(4, 8)]);
}

#[test]
fn ordinary_searches_preserve_secondary_selections() {
    let mut buffer = TextBuffer::new("red blue red blue");
    buffer.ensure_view(1);
    buffer.views.get_mut(&1).unwrap().selection = Selection::new(
        SmallVec::from_vec(vec![Range::new(0, 3), Range::new(9, 12)]),
        0,
    );
    buffer.execute_command(1, "search-forward").unwrap();
    buffer
        .submit_prompt(1, TextPromptKind::SearchForward, "blue")
        .unwrap();
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[Range::new(4, 8), Range::new(9, 12)]
    );
}

#[test]
fn select_mode_adds_the_prompt_match_and_repeated_searches_move_only_the_primary() {
    let mut buffer = TextBuffer::new("red blue red blue");
    buffer.ensure_view(1);
    buffer.views.get_mut(&1).unwrap().selection = Selection::single(0, 3);
    buffer.execute_command(1, "select-mode").unwrap();
    buffer.execute_command(1, "search-forward").unwrap();
    buffer
        .preview_prompt(1, TextPromptKind::SearchForward, "blue")
        .unwrap();
    buffer
        .submit_prompt(1, TextPromptKind::SearchForward, "blue")
        .unwrap();
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[Range::new(0, 3), Range::new(4, 8)]
    );
    buffer.execute_command(1, "search-next").unwrap();
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[Range::new(0, 3), Range::new(13, 17)]
    );
    buffer.execute_command(1, "search-previous").unwrap();
    assert_eq!(
        buffer.views[&1].selection.ranges(),
        &[Range::new(0, 3), Range::new(4, 8)]
    );
}

#[test]
fn cancelling_a_search_restores_the_selection_mode_and_viewport() {
    let mut buffer = TextBuffer::new(&format!("{}target\n", "line\n".repeat(80)));
    buffer.execute_command(1, "select-mode").unwrap();
    buffer.render(1, 20, 4, true);
    let original = buffer.views[&1].clone();
    buffer.execute_command(1, "search-forward").unwrap();
    buffer
        .preview_prompt(1, TextPromptKind::SearchForward, "target")
        .unwrap();
    buffer.render(1, 20, 4, true);
    assert!(buffer.views[&1].scroll > original.scroll);
    buffer.input_text(1, "Esc").unwrap();
    let view = &buffer.views[&1];
    assert_eq!(view.selection, original.selection);
    assert_eq!(view.mode, original.mode);
    assert_eq!(
        (view.scroll, view.horizontal_scroll),
        (original.scroll, original.horizontal_scroll)
    );
    assert_eq!(view.scroll_mode(), original.scroll_mode());
}

#[test]
fn wrapped_rows_keep_source_positions_through_selection_and_resize() {
    let mut buffer = TextBuffer::new("abc界e\u{301}f\nlast");
    let render = buffer.render_wrapped(1, 4, 4, true, "");
    assert_eq!(rendered_text(&render), "abc\n界e\u{301}f\n\nlast");
    assert_eq!(render.source_lines, [Some(0), None, None, Some(1)]);
    assert_eq!(render.hit_positions[0], [0, 1, 2, 2]);
    assert_eq!(render.hit_positions[1], [3, 3, 4, 6]);

    buffer.select_at(1, render.hit_positions[1][2], false);
    let selected = buffer.render_wrapped(1, 4, 3, true, "");
    assert_eq!(selected.cursor, Some((2, 1)));
    assert_eq!(styled_text(&selected, SELECTION_STYLE), "e\u{301}");
    let wide = buffer.render_wrapped(1, 8, 3, true, "");
    assert_eq!(wide.cursor, Some((5, 0)));
    assert_eq!(wide.source_lines, [Some(0), Some(1)]);
}

#[test]
fn wrapped_tabs_use_screen_columns_and_copy_only_source_text() {
    let mut buffer = TextBuffer::new("abcdef\t界");
    let render = buffer.render_wrapped(1, 6, 3, true, "好");
    assert_eq!(rendered_text(&render), "abcdef\n好  界\n好");
    assert_eq!(render.hit_positions[1], [6, 6, 6, 6, 7, 7]);
    assert_eq!(render.hit_positions[2], [8; 6]);

    buffer.select_at(1, render.hit_positions[1][0], false);
    buffer.select_at(1, render.hit_positions[1][5], true);
    let selected = buffer.render_wrapped(1, 6, 3, true, "好");
    assert_eq!(selected.cursor, Some((4, 1)));
    assert_eq!(styled_text(&selected, SELECTION_STYLE), "  界");
    let copied = buffer.execute_command(1, "yank-to-clipboard").unwrap();
    assert_eq!(copied.clipboard.as_deref(), Some("\t界"));
}

#[test]
fn wrapped_rows_measure_each_indicator_grapheme_as_the_terminal_does() {
    let mut buffer = TextBuffer::new("abcdefg");
    buffer.select_at(1, 6, false);
    // Arabic lam and alef can form a ligature, but terminal clipping counts two cells.
    let render = buffer.render_wrapped(1, 4, 3, true, "لا");
    assert_eq!(rendered_text(&render), "abcd\nلاef\nلاg");
    assert_eq!(render.hit_positions[1], [4, 4, 4, 5]);
    assert_eq!(render.cursor, Some((2, 2)));
}

#[test]
fn full_rows_keep_the_line_ending_visible_when_the_cursor_moves_away() {
    let mut buffer = TextBuffer::new("abcd\r\nefgh");
    for position in [4, 10, 0] {
        buffer.select_at(1, position, false);
        let render = buffer.render_wrapped(1, 4, 4, true, "↪ ");
        assert_eq!(rendered_text(&render), "abcd\n↪ \nefgh\n↪ ");
        assert_eq!(render.source_lines, [Some(0), None, Some(1), None]);
    }
    let lines = buffer.wrapped_view_source_lines(1, 4, 4, "↪ ");
    assert_eq!(
        lines
            .iter()
            .map(|line| (line.text.as_str(), line.end_of_line))
            .collect::<Vec<_>>(),
        [("abcd", false), ("\r\n", true), ("efgh", false), ("", true)]
    );
}

#[test]
fn projected_wrapping_counts_crlf_as_one_cell_and_keeps_empty_lines() {
    let buffer = TextBuffer::new("abc界e\u{301}f\r\nabcde\tf\n");
    for (line, expected) in [(0, &[0, 3, 7][..]), (1, &[9, 13, 15]), (2, &[17])] {
        assert_eq!(
            buffer.wrapped_line_starts(line, 4, 0).collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn full_projected_rows_leave_the_cursor_a_cell_at_newline_and_eof() {
    let mut buffer = TextBuffer::new("abcd\nefgh");
    assert_eq!(
        buffer.wrapped_line_starts(0, 4, 0).collect::<Vec<_>>(),
        [0, 4]
    );
    assert_eq!(
        buffer.wrapped_line_starts(1, 4, 0).collect::<Vec<_>>(),
        [5, 9]
    );

    buffer.set_text_mode(1, TextMode::Insert).unwrap();
    for (position, row) in [(4, 1), (9, 3)] {
        buffer.select_at(1, position, false);
        let rows = vec![0..4, 4..5, 5..9, 9..9];
        let rendered = buffer.render_wrapped_projected(1, 4, rows, true, None, "↪ ");
        assert_eq!(rendered_text(&rendered), "abcd\n↪ \nefgh\n↪ ");
        assert_eq!(rendered.cursor, Some((2, row)));
        assert_eq!(rendered.hit_positions[usize::from(row)], [position; 4]);
    }
}

#[test]
fn projected_jumps_wait_for_the_target_even_in_an_unfocused_pane() {
    let mut buffer = TextBuffer::new("one\ntwo\nabcdefgh");
    buffer.jump_to_line(1, 2);
    buffer.render_at(1, 4, 2, 0, true);
    buffer.render_at(1, 0, 1, 2, true);
    assert!(buffer.view(1).jump_pending());
    let frame = buffer.render_at(1, 4, 1, 2, false);
    assert_eq!(frame.cursor, None);
    assert!(!buffer.view(1).jump_pending());

    buffer.jump_to_position(1, 12);
    buffer.render_wrapped_projected(1, 4, vec![0..4, 8..12], true, None, "");
    assert!(buffer.view(1).jump_pending());
    let frame = buffer.render_wrapped_projected(1, 4, vec![8..12, 12..16], true, None, "");
    assert_eq!(frame.cursor, Some((0, 1)));
    assert!(!buffer.view(1).jump_pending());
}

#[test]
fn wrapped_projection_limits_word_jumps_to_visible_fragments() {
    let mut buffer = TextBuffer::new("hide beta\nhidden\nfour");
    let rows = vec![5..10, 17..21];
    buffer.select_at(1, 5, false);
    let selected = [5..7, 18..20];
    let rendered = buffer.render_wrapped_projected(1, 5, rows.clone(), true, Some(&selected), "");
    assert_eq!(rendered.source_lines, [None, Some(2)]);
    assert_eq!(rendered.cursor, Some((0, 0)));
    assert_eq!(
        rendered.hit_positions,
        [vec![5, 6, 7, 8, 9], vec![17, 18, 19, 20, 21]]
    );
    assert_eq!(styled_text(&rendered, SELECTION_STYLE), "beou");

    buffer.execute_command(1, "goto-word").unwrap();
    let rendered = buffer.render_wrapped_projected(1, 5, rows, true, None, "");
    assert_eq!(rendered_text(&rendered), "beta\naaur");
}

#[test]
fn wrapped_scroll_moves_by_screen_rows_and_editing_follows_the_cursor() {
    let mut buffer = TextBuffer::new("abcdefghijkl");
    buffer.render_wrapped(1, 4, 2, true, "");
    buffer.scroll_view(1, 0, 1);
    let scrolled = buffer.render_wrapped(1, 4, 2, true, "");
    assert_eq!(rendered_text(&scrolled), "efgh\nijkl");
    assert_eq!(scrolled.cursor, None);
    let lines = buffer.wrapped_view_source_lines(1, 4, 2, "");
    assert_eq!((lines[0].first_char, lines[0].first_column), (4, 4));
    assert_eq!(lines[1].text, "ijkl");

    buffer.render_wrapped(1, 4, 1, true, "");
    buffer.scroll_view(1, 0, -1);
    assert_eq!(
        rendered_text(&buffer.render_wrapped(1, 4, 1, true, "")),
        "abcd"
    );
    buffer.set_text_mode(1, TextMode::Insert).unwrap();
    buffer.select_at(1, 12, false);
    let end = buffer.render_wrapped(1, 4, 2, true, "");
    assert_eq!(end.cursor, Some((0, 1)));
    buffer.scroll_view(1, 0, -2);
    buffer.input_text(1, "m").unwrap();
    let edited = buffer.render_wrapped(1, 4, 2, true, "");
    assert_eq!(rendered_text(&edited), "ijkl\nm");
    assert_eq!(edited.cursor, Some((1, 1)));
    assert_eq!(buffer.text(), "abcdefghijklm");

    buffer.scroll_view(1, 0, -2);
    buffer.paste_text(1, "no").unwrap();
    let pasted = buffer.render_wrapped(1, 4, 2, true, "");
    assert_eq!(rendered_text(&pasted), "ijkl\nmno");
    assert_eq!(pasted.cursor, Some((3, 1)));
}

#[test]
fn a_lone_carriage_return_occupies_one_cell_even_at_a_wrap_boundary() {
    let mut buffer = TextBuffer::new("a\rb\r\nc");
    buffer.select_at(1, 2, false);
    let wide = buffer.render_wrapped(1, 8, 3, true, "");
    assert_eq!(rendered_text(&wide), "a␍b\nc");
    assert_eq!(wide.cursor, Some((2, 0)));

    let narrow = buffer.render_wrapped(1, 2, 3, true, "↪ ");
    assert_eq!(rendered_text(&narrow), "a␍\nb\nc");
    assert_eq!(narrow.cursor, Some((0, 1)));
    assert_eq!(narrow.hit_positions[0], [0, 1]);
    let lines = buffer.wrapped_view_source_lines(1, 2, 3, "");
    assert_eq!(
        (lines[1].line, lines[1].first_char, lines[1].first_column),
        (0, 2, 2)
    );
}

#[test]
fn wrapped_keycaps_use_the_same_cell_width_for_line_breaks_and_the_cursor() {
    let mut buffer = TextBuffer::new("*️⃣abcd");
    buffer.select_at(1, 5, false);
    let render = buffer.render_wrapped(1, 4, 2, true, "");
    assert_eq!(rendered_text(&render), "*️⃣ab\ncd");
    assert_eq!(render.cursor, Some((0, 1)));
    assert_eq!(render.hit_positions[0], [0, 0, 3, 4]);
}

#[test]
fn cancelling_search_restores_a_manually_scrolled_continuation() {
    let mut buffer = TextBuffer::new("abcdefghijklmnop");
    buffer.render_wrapped(1, 4, 2, true, "");
    buffer.scroll_view(1, 0, 2);
    assert_eq!(
        rendered_text(&buffer.render_wrapped(1, 4, 2, true, "")),
        "ijkl\nmnop"
    );
    buffer.execute(1, TextCommand::SearchForward).unwrap();
    buffer.input_text(1, "b").unwrap();
    assert_eq!(
        buffer.render_wrapped(1, 4, 2, true, "").cursor,
        Some((1, 0))
    );
    buffer.input_text(1, "Esc").unwrap();
    assert_eq!(
        rendered_text(&buffer.render_wrapped(1, 4, 2, true, "")),
        "ijkl\nmnop"
    );
}

#[test]
fn restored_wrapped_views_preserve_manual_scroll_and_reveal_a_followed_cursor() {
    let mut buffer = TextBuffer::new("abcdefghijklmnop");
    buffer.select_at(1, 15, false);
    buffer.render_wrapped(1, 8, 2, true, "");
    let position = buffer.view(1).workspace_state();
    buffer.restore_workspace_view(2, &position).unwrap();
    assert_eq!(
        buffer.render_wrapped(2, 4, 2, true, "").cursor,
        Some((3, 1))
    );
    buffer.scroll_view(2, 0, -1);
    let position = buffer.view(2).workspace_state();
    buffer.restore_workspace_view(3, &position).unwrap();
    assert_eq!(
        rendered_text(&buffer.render_wrapped(3, 4, 2, true, "")),
        "efgh\nijkl"
    );
}

#[test]
fn line_jumps_wait_for_layout_and_center_even_visible_targets() {
    let mut buffer = TextBuffer::new(&"x\n".repeat(12));
    buffer.jump_to_line(1, 4);
    buffer.layout_text_view(1, 8, 0);
    assert_eq!(buffer.render(1, 8, 5, true).cursor, Some((0, 2)));

    buffer.jump_to_line(1, 6);
    let visible = buffer.render(1, 8, 5, true);
    assert_eq!(visible.scroll, 4);
    assert_eq!(visible.cursor, Some((0, 2)));
    assert_eq!(buffer.render(1, 8, 7, true).cursor, Some((0, 2)));

    buffer.execute(1, TextCommand::GotoFileEnd).unwrap();
    assert_eq!(buffer.render(1, 8, 5, true).cursor, Some((0, 2)));
}

#[test]
fn scrolling_after_a_jump_to_eof_can_reduce_but_not_increase_blank_space() {
    for (source, wrapped) in [
        ("aa\nbb\ncc\ndd\nee\nff\ngg\nhh\ni", false),
        ("aabbccddeeffgghhi", true),
    ] {
        let mut buffer = TextBuffer::new(source);
        buffer.jump_to_position(1, buffer.rope().len_chars() - 1);
        let render = |buffer: &mut TextBuffer| {
            if wrapped {
                buffer.render_wrapped(1, 2, 5, true, "")
            } else {
                buffer.render(1, 2, 5, true)
            }
        };
        assert_eq!(render(&mut buffer).cursor, Some((0, 2)));

        for (delta, expected) in [
            (1, "gg\nhh\ni"),
            (-1, "ff\ngg\nhh\ni"),
            (1, "ff\ngg\nhh\ni"),
            (-5, "aa\nbb\ncc\ndd\nee"),
            (10, "ee\nff\ngg\nhh\ni"),
        ] {
            buffer.scroll_view(1, 0, delta);
            let frame = render(&mut buffer);
            assert_eq!(
                rendered_text(&frame),
                expected,
                "wrapped={wrapped}, delta={delta}"
            );
        }
    }
}

#[test]
fn moving_or_scrolling_before_layout_cancels_jump_centering() {
    let mut buffer = TextBuffer::new(&"x\n".repeat(20));
    buffer.render(1, 8, 5, true);
    buffer.jump_to_line(1, 10);
    buffer.execute(1, TextCommand::MoveDown).unwrap();
    let moved = buffer.render(1, 8, 5, true);
    assert_eq!(moved.scroll, 7);
    assert_eq!(moved.cursor, Some((0, 4)));

    buffer.jump_to_line(1, 18);
    buffer.scroll_view(1, 0, 1);
    assert!(!buffer.view(1).jump_pending());
    let scrolled = buffer.render(1, 8, 5, true);
    assert_eq!(scrolled.scroll, 8);
    assert_eq!(scrolled.cursor, None);
}

#[test]
fn search_centers_on_submit_and_repeat_but_only_follows_the_preview() {
    let mut buffer = TextBuffer::new(&format!("{}x\n{}x", "a\n".repeat(8), "b\n".repeat(8)));
    buffer.render(1, 8, 5, true);
    buffer.execute(1, TextCommand::SearchForward).unwrap();
    buffer
        .preview_prompt(1, TextPromptKind::SearchForward, "x")
        .unwrap();
    assert_eq!(buffer.render(1, 8, 5, true).cursor, Some((0, 4)));
    buffer
        .submit_prompt(1, TextPromptKind::SearchForward, "x")
        .unwrap();
    assert_eq!(buffer.render(1, 8, 5, true).cursor, Some((0, 2)));
    buffer.execute(1, TextCommand::SearchNext).unwrap();
    let repeated = buffer.render(1, 8, 5, true);
    assert_eq!(repeated.scroll, 15);
    assert_eq!(repeated.cursor, Some((0, 2)));
}

#[test]
fn jump_back_keeps_the_line_ending_cursor_visible_after_manual_scroll() {
    let mut buffer = TextBuffer::new("abcdefgh\nfoo\n");
    buffer.select_at(1, 8, false);
    buffer.render(1, 4, 2, true);
    buffer.scroll_view(1, 0, -1);
    let before = buffer.render(1, 4, 2, true);
    assert_eq!(before.cursor, Some((3, 0)));

    let jump = buffer.track_jump(1);
    buffer.execute(1, TextCommand::GotoFileStart).unwrap();
    buffer.render(1, 4, 2, true);
    buffer.restore_jump(1, &jump);
    let restored = buffer.render(1, 4, 2, true);
    assert_eq!(restored.cursor, Some((3, 0)));
    assert_eq!(restored.hit_positions[0][0], 5);

    let wide = buffer.render(1, 9, 2, true);
    assert_eq!(wide.cursor, Some((8, 0)));
}

#[test]
fn jump_back_preserves_a_wrapped_continuation_above_empty_space_at_eof() {
    let mut buffer = TextBuffer::new("ABCDEFGHIJKLMNO");
    buffer.select_at(1, 14, false);
    buffer.render_wrapped(1, 4, 2, true, ">");
    let before = buffer.render_wrapped(1, 4, 4, true, ">");
    assert_eq!(rendered_text(&before), ">KLM\n>NO");

    let jump = buffer.track_jump(1);
    buffer.execute(1, TextCommand::GotoFileStart).unwrap();
    buffer.render_wrapped(1, 4, 4, true, ">");
    buffer.restore_jump(1, &jump);
    let restored = buffer.render_wrapped(1, 4, 4, true, ">");
    assert_eq!(rendered_text(&restored), ">KLM\n>NO");
    assert_eq!(restored.cursor, Some((2, 1)));

    buffer.restore_jump(1, &jump);
    let wide = buffer.render_wrapped(1, 16, 4, true, ">");
    assert_eq!(rendered_text(&wide), "ABCDEFGHIJKLMNO");
}

#[test]
fn jump_back_tracks_the_top_row_through_an_edit_in_another_view() {
    let mut buffer = TextBuffer::new("one\ntwo\nthree\nfour\nfive");
    buffer.select_at(1, buffer.rope().line_to_char(3), false);
    buffer.render(1, 8, 2, true);
    buffer.select_at(1, buffer.rope().line_to_char(2), false);
    let jump = buffer.track_jump(1);
    buffer.execute(1, TextCommand::GotoFileStart).unwrap();

    buffer.set_text_mode(2, TextMode::Insert).unwrap();
    buffer.input_text(2, "new\n").unwrap();
    buffer.restore_jump(1, &jump);
    let restored = buffer.render(1, 8, 2, true);
    assert_eq!(rendered_text(&restored), "three\nfour");
    assert_eq!(restored.cursor, Some((0, 0)));
}
