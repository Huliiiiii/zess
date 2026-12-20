use super::*;

#[test]
fn word_jump_prompts_show_which_label_letter_is_still_needed() {
    let mut buffer = TextBuffer::new("alpha beta");
    buffer.render(1, 40, 2, true);
    buffer.execute_command(1, "goto-word").unwrap();
    assert_eq!(
        buffer.pending_input(1),
        "Goto word: type a two-letter label · Esc to cancel"
    );
    buffer.input_text(1, "a").unwrap();
    assert_eq!(
        buffer.pending_input(1),
        "Goto word: a_ (type the second letter) · Esc to cancel"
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
fn word_jump_skips_hidden_source_lines_in_a_projected_view() {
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
    assert!(view.scroll_mode == original.scroll_mode);
}
