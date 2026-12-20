use super::*;

#[test]
fn preview_source_maps_remain_attached_to_each_viewport() {
    let mut text = TextBuffer::new("abcdefg");
    let mut narrow = PreviewViewport::default();
    let mut wide = PreviewViewport::default();
    text.render_preview(&mut narrow, 3, 1, true);
    text.render_preview(&mut wide, 5, 1, true);
    assert_eq!(narrow.hit_positions, vec![vec![0, 1, 2]]);
    assert_eq!(wide.hit_positions, vec![vec![0, 1, 2, 3, 4]]);
    assert_eq!(
        text.surface_source_lines(&mut narrow, 3, 1, true)[0].text,
        "abc"
    );
    assert_eq!(
        text.surface_source_lines(&mut wide, 5, 1, true)[0].text,
        "abcde"
    );
}

#[test]
fn preview_painting_uses_only_the_viewport_and_leaves_editing_views_unallocated() {
    let mut buffer = TextBuffer::new("\t界a\u{301}🙂Z0123456789\nsecond\nthird");
    buffer.set_readonly(true);
    let mut viewport = PreviewViewport::default();
    let text = |rows: Vec<FrameRow>| {
        rows.into_iter()
            .map(|row| {
                row.spans
                    .into_iter()
                    .map(|span| span.text)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 10, 2, false)),
        ["    界a\u{301}🙂Z", "second"]
    );
    assert!(buffer.views.is_empty());
    viewport.scroll = 20;
    viewport.horizontal_scroll = 20;
    let rows = buffer.render_preview(&mut viewport, 10, 2, false);
    assert_eq!(viewport.scroll, 1);
    assert_eq!(viewport.horizontal_scroll, 10);
    assert!(
        rows.iter()
            .flat_map(|row| &row.spans)
            .all(|span| span.style.is_empty())
    );
    assert!(buffer.views.is_empty());
    buffer.replace_readonly("short").unwrap();
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 10, 2, false)),
        ["short"]
    );
    assert_eq!(viewport.scroll, 0);
    assert_eq!(viewport.horizontal_scroll, 0);
    assert!(buffer.views.is_empty());
    viewport.horizontal_scroll = 20;
    let mut replacement = TextBuffer::new("tiny");
    assert_eq!(
        text(replacement.render_preview(&mut viewport, 10, 2, false)),
        ["tiny"]
    );
    assert_eq!(viewport.horizontal_scroll, 0);
    assert!(replacement.views.is_empty());
}

fn source_text(lines: Vec<SourceLine>) -> Vec<(usize, usize, String)> {
    lines
        .into_iter()
        .map(|line| (line.line, line.first_char, line.text))
        .collect()
}

#[test]
fn visible_source_fragments_preserve_character_offsets_after_horizontal_scrolling() {
    let mut buffer = TextBuffer::new("\t界a\u{301}🙂Z0123456789\nsecond");
    buffer.view_source_lines(1, 4, 1);
    buffer.scroll_view(1, 5, 0);
    assert_eq!(
        source_text(buffer.view_source_lines(1, 4, 1)),
        vec![(0, 1, "界a\u{301}🙂".into())]
    );

    let mut viewport = PreviewViewport {
        horizontal_scroll: 5,
        ..PreviewViewport::default()
    };
    assert_eq!(
        source_text(buffer.surface_source_lines(&mut viewport, 4, 1, false)),
        vec![(0, 1, "界a\u{301}🙂".into())]
    );
}

#[test]
fn visible_source_fragments_bound_large_lines_to_the_viewport() {
    let mut buffer = TextBuffer::new(&"a".repeat(20 * 1024 * 1024));
    assert_eq!(
        source_text(buffer.view_source_lines(1, 80, 2)),
        vec![(0, 0, "a".repeat(80))]
    );
    let mut viewport = PreviewViewport::default();
    assert_eq!(
        source_text(buffer.surface_source_lines(&mut viewport, 80, 2, true)),
        vec![(0, 0, "a".repeat(160))]
    );
}

#[test]
fn wrapped_previews_scroll_through_visual_lines_and_reflow_after_resize() {
    let mut buffer = TextBuffer::new("abcdefghijklmnopqrstuvwx\ntail");
    buffer.set_readonly(true);
    let mut viewport = PreviewViewport::default();
    let text = |rows: Vec<FrameRow>| {
        rows.into_iter()
            .map(|row| {
                row.spans
                    .into_iter()
                    .map(|span| span.text)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 8, 2, true)),
        ["abcdefgh", "ijklmnop"]
    );
    let layout = buffer.preview_wrap.as_ref().unwrap();
    assert_eq!(layout.rows.len(), 3);
    assert!(!layout.complete);
    assert_eq!(
        source_text(buffer.surface_source_lines(&mut viewport, 8, 2, true)),
        vec![(0, 0, "abcdefghijklmnop".into())]
    );
    viewport.scroll = 99;
    viewport.horizontal_scroll = 99;
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 8, 2, true)),
        ["qrstuvwx", "tail"]
    );
    assert_eq!(viewport.scroll, 2);
    assert_eq!(viewport.horizontal_scroll, 0);
    assert_eq!(
        source_text(buffer.surface_source_lines(&mut viewport, 8, 2, true)),
        vec![(0, 16, "qrstuvwx\n".into()), (1, 25, "tail".into())]
    );
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 24, 2, true)),
        ["abcdefghijklmnopqrstuvwx", "tail"]
    );
    assert_eq!(viewport.scroll, 0);
    buffer.replace_readonly("short").unwrap();
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 8, 2, true)),
        ["short"]
    );
    assert!(buffer.views.is_empty());
}

#[test]
fn wrapped_previews_preserve_graphemes_and_expand_tabs() {
    let mut buffer = TextBuffer::new("\t界a\u{301}🙂z0123456789");
    let mut viewport = PreviewViewport::default();
    let rows = buffer.render_preview(&mut viewport, 8, 8, true);
    let text = rows
        .iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert!(
        text.iter()
            .all(|row| UnicodeWidthStr::width(row.as_str()) <= 8),
        "{text:?}"
    );
    assert_eq!(text.concat(), "    界a\u{301}🙂z0123456789");
    viewport.scroll = 0;
    let rows = buffer.render_preview(&mut viewport, 8, 1, false);
    assert_eq!(
        rows[0]
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "    界a\u{301} "
    );
}

#[test]
fn wrapped_previews_align_tabs_with_their_visual_line() {
    let mut buffer = TextBuffer::new("aaaaaaa🙂\tZ");
    let mut viewport = PreviewViewport::default();
    let rows = buffer.render_preview(&mut viewport, 8, 3, true);
    let text = rows
        .iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert_eq!(text, ["aaaaaaa", "🙂  Z"]);
}

#[test]
fn wrapped_previews_keep_text_after_tabs_and_wide_characters_in_narrow_viewports() {
    let mut buffer = TextBuffer::new("\t界Z");
    for width in [1, 2, 3] {
        let mut viewport = PreviewViewport::default();
        let rows = buffer.render_preview(&mut viewport, width, 12, true);
        let text = rows
            .iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(
            text.iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= width)
        );
        assert!(text.concat().ends_with('Z'), "{width}: {text:?}");
    }
}

#[test]
fn wrapped_previews_preserve_empty_lines_and_the_final_line() {
    let mut buffer = TextBuffer::new("abcd\n\n界e\u{301}🙂\n");
    let mut viewport = PreviewViewport::default();
    let text = |rows: Vec<FrameRow>| {
        rows.into_iter()
            .map(|row| {
                row.spans
                    .into_iter()
                    .map(|span| span.text)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 4, 2, true)),
        ["abcd", ""]
    );
    viewport.scroll = 2;
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 4, 2, true)),
        ["界e\u{301}", "🙂"]
    );
    viewport.scroll = 99;
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 4, 2, true)),
        ["🙂", ""]
    );
    assert_eq!(viewport.scroll, 3);
    viewport.scroll = 1;
    assert_eq!(
        text(buffer.render_preview(&mut viewport, 4, 3, true)),
        ["", "界e\u{301}", "🙂"]
    );
}

#[test]
fn wrapped_previews_page_through_a_long_single_line_in_both_directions() {
    let lines = (0..10_000)
        .map(|index| format!("{index:05}界🙂e\u{301}|"))
        .collect::<Vec<_>>();
    let mut buffer = TextBuffer::new(&lines.concat());
    let mut viewport = PreviewViewport::default();
    for start in [0, 5000, 5001, 9997, 5000] {
        viewport.scroll = start;
        let rows = buffer.render_preview(&mut viewport, 11, 3, true);
        let text = rows
            .iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert_eq!(text, lines[start..start + 3]);
        assert_eq!(viewport.scroll, start);
    }
}

#[test]
fn horizontal_scroll_stays_at_zero_when_lines_fit_the_viewport() {
    let mut buffer = TextBuffer::new("abc\nwxyz");

    assert_eq!(rendered_text(&buffer.render(1, 4, 2, false)), "abc\nwxyz");

    buffer.scroll_view(1, 20, 0);

    assert_eq!(rendered_text(&buffer.render(1, 4, 2, false)), "abc\nwxyz");
}

#[test]
fn preview_scroll_stops_when_the_last_line_reaches_the_bottom() {
    let mut buffer = TextBuffer::new("one\ntwo\nthree\nfour");
    assert_eq!(
        rendered_text(&buffer.render(1, 20, 3, false)),
        "one\ntwo\nthree"
    );
    buffer.scroll_view(1, 0, 20);
    assert_eq!(
        rendered_text(&buffer.render(1, 20, 3, false)),
        "two\nthree\nfour"
    );
    assert_eq!(
        rendered_text(&buffer.render(1, 20, 5, false)),
        "one\ntwo\nthree\nfour"
    );
}

#[test]
fn preview_highlights_follow_the_latest_contents_after_background_parsing() {
    let mut buffer = TextBuffer::new_preview_with_path("// old comment\n", Path::new("test.rs"));
    buffer.set_readonly(true);
    buffer.replace_readonly("fn latest() {}\n").unwrap();
    wait_for_highlight_refresh(&mut buffer);
    let rendered = buffer.render(1, 80, 1, false);
    assert_eq!(styled_text(&rendered, "keyword.function"), "fn");
    assert_eq!(styled_text(&rendered, "comment.line"), "");
    assert!(buffer.syntax_error().is_none());

    buffer.replace_readonly("// new comment\n").unwrap();
    wait_for_highlight_refresh(&mut buffer);
    let rendered = buffer.render(1, 80, 1, false);
    assert_eq!(styled_text(&rendered, "comment.line"), "// new comment");
    assert_eq!(styled_text(&rendered, "keyword.function"), "");
}

#[test]
fn preview_highlighting_remains_aligned_after_multibyte_text() {
    let mut buffer =
        TextBuffer::new_preview_with_path("/*界*/ fn example() {}\n", Path::new("test.rs"));
    wait_for_highlight_refresh(&mut buffer);

    for (width, soft_wrap) in [(40, false), (4, true)] {
        let rows = buffer.render_preview(&mut PreviewViewport::default(), width, 8, soft_wrap);
        let styled = |style: &str| {
            rows.iter()
                .flat_map(|row| &row.spans)
                .filter(|span| span.style == style)
                .map(|span| span.text.as_str())
                .collect::<String>()
        };
        assert_eq!(styled("comment.block"), "/*界*/");
        assert_eq!(styled("keyword.function"), "fn");
    }
}

#[test]
fn horizontal_scroll_uses_display_columns_for_wide_text_tabs_and_crlf() {
    let mut buffer = TextBuffer::new("中\tX\r\n");

    assert_eq!(rendered_text(&buffer.render(1, 4, 1, false)), "中  ");

    buffer.scroll_view(1, 20, 0);

    assert_eq!(rendered_text(&buffer.render(1, 4, 1, false)), "   X");

    buffer.scroll_view(1, -20, 0);

    assert_eq!(rendered_text(&buffer.render(1, 4, 1, false)), "中  ");
}

#[test]
fn widening_the_viewport_or_shortening_content_clamps_horizontal_scroll() {
    let mut buffer = TextBuffer::new("abcdefghijkl");

    buffer.render(1, 4, 1, false);
    buffer.scroll_view(1, 20, 0);
    assert_eq!(rendered_text(&buffer.render(1, 4, 1, false)), "ijkl");

    assert_eq!(rendered_text(&buffer.render(1, 9, 1, false)), "defghijkl");

    buffer.set_readonly(true);
    buffer.replace_readonly("abc").unwrap();

    assert_eq!(rendered_text(&buffer.render(1, 9, 1, false)), "abc");
}

#[test]
fn joined_emoji_occupy_two_display_columns() {
    let mut buffer = TextBuffer::new("\n👨‍👩‍👧‍👦x\n");
    let frame = buffer.render(1, 3, 2, false);
    assert_eq!(rendered_text(&frame), "\n👨‍👩‍👧‍👦x");

    let frame = buffer.render(1, 2, 2, false);
    assert_eq!(rendered_text(&frame), "\n👨‍👩‍👧‍👦");
}

#[test]
fn zero_width_graphemes_keep_following_text_aligned_with_mouse_selection() {
    let mut buffer = TextBuffer::new("a\u{200b}b");
    let frame = buffer.render(1, 3, 1, false);

    assert_eq!(rendered_text(&frame), "a b");
    assert_eq!(frame.hit_positions[0], [0, 1, 2]);

    buffer.select_at(1, frame.hit_positions[0][2], false);
    buffer.execute_command(1, "delete").unwrap();

    assert_eq!(buffer.text(), "a\u{200b}");
}

#[test]
fn half_pages_move_the_text_viewport_and_leave_space_below_the_last_line() {
    let text = (0..40)
        .map(|index| format!("line-{index:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut buffer = TextBuffer::new(&text);
    buffer.render(1, 20, 20, true);
    buffer.execute(1, TextCommand::PageHalfDown).unwrap();
    let frame = buffer.render(1, 20, 20, true);
    assert_eq!(buffer.view(1).cursor().0, 10);
    assert_eq!(frame.scroll, 5);
    assert_eq!(
        rendered_text(&frame),
        (5..25)
            .map(|index| format!("line-{index:02}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    buffer.execute(1, TextCommand::PageHalfUp).unwrap();
    assert_eq!(buffer.render(1, 20, 20, true).scroll, 0);
    assert_eq!(buffer.view(1).cursor().0, 0);
    for _ in 0..4 {
        buffer.execute(1, TextCommand::PageHalfDown).unwrap();
        buffer.render(1, 20, 20, true);
    }
    let frame = buffer.render(1, 20, 20, true);
    assert_eq!(buffer.view(1).cursor().0, 39);
    assert_eq!(frame.scroll, 34);
    assert_eq!(frame.rows.len(), 6);
    assert_eq!(
        rendered_text(&frame),
        "line-34\nline-35\nline-36\nline-37\nline-38\nline-39"
    );
}

#[test]
fn half_pages_keep_short_text_at_the_top() {
    let mut buffer = TextBuffer::new("one\ntwo\nthree");
    buffer.render(1, 20, 20, true);
    buffer.execute(1, TextCommand::PageHalfDown).unwrap();
    assert_eq!(buffer.render(1, 20, 20, true).scroll, 0);
    assert_eq!(buffer.view(1).cursor().0, 2);
}

#[test]
fn counted_half_pages_extend_text_selections_and_scroll_the_viewport() {
    let mut buffer = TextBuffer::new(&"line\n".repeat(40));
    buffer.render(1, 20, 20, true);
    for command in [
        TextCommand::SelectMode,
        TextCommand::Count2,
        TextCommand::PageHalfDown,
    ] {
        buffer.execute(1, command).unwrap();
    }
    assert_eq!(buffer.render(1, 20, 20, true).scroll, 15);
    let selection = &buffer.selections(1)[0];
    assert_eq!((selection.row, selection.anchor_row), (20, 0));
}

#[test]
fn selection_rendering_preserves_unicode_reverse_ranges_and_empty_cursors() {
    let mut buffer = TextBuffer::new("a\u{301} 中z");
    buffer.ensure_view(1);
    let view = buffer.views.get_mut(&1).unwrap();
    view.mode = TextMode::Insert;
    view.selection = Selection::new(
        SmallVec::from_vec(vec![Range::new(0, 2), Range::new(4, 3), Range::point(4)]),
        0,
    );
    let frame = buffer.render(1, 20, 2, true);
    assert_eq!(rendered_text(&frame), "a\u{301} 中z");
    assert_eq!(styled_text(&frame, "selection"), "a\u{301}");
    assert_eq!(styled_text(&frame, "cursor"), "中z");
}

#[test]
fn selection_and_secondary_cursor_styles_follow_focus_and_readonly_state() {
    for (readonly, focused, selected, cursors) in [
        (false, true, "01256", "79"),
        (false, false, "012567", ""),
        (true, true, "01256", "79"),
        (true, false, "", ""),
    ] {
        let mut buffer = TextBuffer::new("0123456789");
        buffer.set_readonly(readonly);
        buffer.ensure_view(1);
        buffer.views.get_mut(&1).unwrap().selection = Selection::new(
            SmallVec::from_vec(vec![Range::new(0, 3), Range::new(5, 8), Range::point(9)]),
            0,
        );

        let frame = buffer.render(1, 10, 1, focused);

        assert_eq!(rendered_text(&frame), "0123456789");
        assert_eq!(styled_text(&frame, "selection"), selected);
        assert_eq!(styled_text(&frame, "cursor"), cursors);
        assert_eq!(frame.cursor, focused.then_some((2, 0)));
    }
}

#[test]
fn selections_crossing_the_viewport_keep_their_styles_and_secondary_cursor() {
    let mut buffer = TextBuffer::new("abc\ndef\nghi\njkl");
    buffer.ensure_view(1);
    let view = buffer.views.get_mut(&1).unwrap();
    view.selection = Selection::new(
        SmallVec::from_vec(vec![Range::point(0), Range::new(2, 14)]),
        0,
    );
    view.scroll = 2;
    view.scroll_mode = ScrollMode::UserControlled;

    let frame = buffer.render(1, 3, 2, true);

    assert_eq!(rendered_text(&frame), "ghi\njkl");
    assert_eq!(styled_text(&frame, "selection"), "ghij");
    assert_eq!(styled_text(&frame, "cursor"), "k");
    assert_eq!(frame.cursor, None);
    assert_eq!(frame.hit_positions, vec![vec![8, 9, 10], vec![12, 13, 14]]);
}

#[test]
fn selection_and_cursor_styles_override_syntax_only_within_their_ranges() {
    let mut buffer = TextBuffer::new_with_path("define x", Path::new("plugin.w"));
    wait_for_highlight_refresh(&mut buffer);
    buffer.ensure_view(1);
    buffer.views.get_mut(&1).unwrap().selection = Selection::new(
        SmallVec::from_vec(vec![Range::new(0, 2), Range::new(3, 5)]),
        0,
    );

    let frame = buffer.render(1, 20, 1, true);

    assert_eq!(rendered_text(&frame), "define x");
    assert_eq!(styled_text(&frame, "selection"), "dei");
    assert_eq!(styled_text(&frame, "cursor"), "n");
    assert_eq!(styled_text(&frame, "keyword"), "fe");
}
