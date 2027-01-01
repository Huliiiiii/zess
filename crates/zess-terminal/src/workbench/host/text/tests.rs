use super::*;
use zess_protocol::SourceHighlight;

fn viewport() -> TextViewport<'static> {
    TextViewport {
        width: 8,
        height: 6,
        gutter: 0,
        numbers: LineNumbers::Absolute,
        horizontal_scroll: 0,
        tab_width: 4,
        selection: None,
        mode: "normal",
        focused: true,
        readonly: false,
        wrap_indicator: None,
    }
}

fn line(number: usize, start: usize, text: &str) -> VisibleTextLine {
    VisibleTextLine {
        line: number,
        first_char: start,
        first_column: 0,
        end_of_line: true,
        highlights: vec![],
        text: text.into(),
    }
}

#[test]
fn a_scrolled_fragment_keeps_its_source_highlights_and_cursor_columns() {
    let mut line = line(4, 9, "\t界a\u{301}b\r\n");
    line.first_column = 3;
    line.highlights = vec![SourceHighlight {
        start: 10,
        end: 11,
        style: "keyword".into(),
    }];
    let selection = ViewSelection::Text {
        ranges: vec![
            TextRange {
                anchor: 11,
                head: 13,
            },
            TextRange {
                anchor: 13,
                head: 14,
            },
        ],
        primary: 0,
    };
    let (rows, cursor) = render(
        &[line],
        &TextViewport {
            horizontal_scroll: 5,
            width: 6,
            gutter: 2,
            selection: Some(&selection),
            ..viewport()
        },
    );
    assert_eq!(cursor, Some((3, 0)));
    assert_eq!(
        rows[0]
            .spans
            .iter()
            .map(|span| (span.text.as_str(), span.style.as_str()))
            .collect::<Vec<_>>(),
        [
            ("5 ", "linenr.current"),
            (" ", "keyword"),
            ("a\u{301}", "selection"),
            ("b", "cursor")
        ]
    );
}

#[test]
fn selection_and_secondary_cursors_preserve_syntax_attributes() {
    use std::collections::HashMap;

    use zess_ui::{StyleAttribute, StyleColor, TextStyle};

    let mut line = line(0, 0, "x //hi");
    line.highlights = vec![SourceHighlight {
        start: 2,
        end: 6,
        style: "comment".into(),
    }];
    let selection = ViewSelection::Text {
        ranges: vec![
            TextRange { anchor: 0, head: 4 },
            TextRange { anchor: 5, head: 6 },
        ],
        primary: 0,
    };
    let (rows, _) = render(
        &[line],
        &TextViewport {
            selection: Some(&selection),
            ..viewport()
        },
    );
    let styles = HashMap::from([(
        "comment".into(),
        TextStyle {
            foreground: Some(StyleColor::Indexed(8)),
            attributes: vec![StyleAttribute::Italic],
            ..TextStyle::default()
        },
    )]);
    let contrast = std::cell::RefCell::default();
    let row = crate::TerminalRow::new(rows.first(), &styles, &contrast);
    let spans = rows[0]
        .spans
        .iter()
        .map(|span| {
            let style = row.style(span);
            (
                span.text.as_str(),
                style.foreground,
                style.background,
                style.attributes,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        spans,
        [
            (
                "x ",
                Some(StyleColor::Indexed(15)),
                Some(StyleColor::Indexed(8)),
                vec![],
            ),
            (
                "//",
                Some(StyleColor::Indexed(15)),
                Some(StyleColor::Indexed(8)),
                vec![StyleAttribute::Italic],
            ),
            (
                "h",
                Some(StyleColor::Indexed(8)),
                None,
                vec![StyleAttribute::Italic],
            ),
            (
                "i",
                Some(StyleColor::Indexed(0)),
                Some(StyleColor::Indexed(15)),
                vec![StyleAttribute::Italic, StyleAttribute::Bold],
            ),
        ]
    );
}

#[test]
fn wrapped_fragments_align_tabs_and_the_line_ending_cursor_after_the_indicator() {
    let mut body = line(2, 12, "\tXY");
    body.first_column = 6;
    body.end_of_line = false;
    let mut ending = line(2, 15, "\r\n");
    ending.first_column = 10;
    let selection = ViewSelection::Text {
        ranges: vec![TextRange {
            anchor: 15,
            head: 17,
        }],
        primary: 0,
    };
    let (rows, cursor) = render(
        &[body, ending, line(3, 17, "z")],
        &TextViewport {
            gutter: 2,
            wrap_indicator: Some("↪ "),
            selection: Some(&selection),
            ..viewport()
        },
    );
    let text = rows
        .iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|s| s.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert_eq!(text, ["  ↪   XY", "  ↪ ", "4 z"]);
    assert_eq!(cursor, Some((4, 1)));
}

#[test]
fn a_zero_width_grapheme_on_a_continuation_keeps_the_next_character_under_the_cursor() {
    let mut fragment = line(0, 4, "\u{200b}x");
    fragment.first_column = 4;
    fragment.end_of_line = false;
    let selection = ViewSelection::Text {
        ranges: vec![TextRange { anchor: 5, head: 5 }],
        primary: 0,
    };
    let (rows, cursor) = render(
        &[fragment],
        &TextViewport {
            width: 4,
            wrap_indicator: Some("↪ "),
            selection: Some(&selection),
            ..viewport()
        },
    );
    let row = rows[0]
        .spans
        .iter()
        .map(|s| s.text.as_str())
        .collect::<String>();
    assert_eq!(row, "↪  x");
    assert_eq!(cursor, Some((3, 0)));
}

#[test]
fn wrapped_previews_start_at_the_visible_fragment_and_realign_tabs_after_a_wrap() {
    let mut first = line(9, 30, "ab界\tc\r\n");
    first.first_column = 11;
    let (rows, cursor) = render(
        &[first, line(10, 37, "d")],
        &TextViewport {
            width: 3,
            wrap_indicator: Some(""),
            readonly: true,
            focused: false,
            ..viewport()
        },
    );
    let rows = rows
        .iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert_eq!(rows, ["ab", "界", "   ", "c", "d"]);
    assert_eq!(cursor, None);
}

#[test]
fn a_fragment_ending_in_a_lone_carriage_return_keeps_its_control_glyph() {
    let mut fragment = line(0, 0, "a\r");
    fragment.end_of_line = false;
    let (rows, _) = render(
        &[fragment],
        &TextViewport {
            width: 2,
            wrap_indicator: Some(""),
            ..viewport()
        },
    );
    assert_eq!(rows[0].spans[0].text, "a␍");
}

#[test]
fn a_selection_ending_after_crlf_places_the_block_cursor_on_the_line_ending() {
    let lines = [line(0, 0, "ab\r\n"), line(1, 4, "")];
    let selection = ViewSelection::Text {
        ranges: vec![TextRange { anchor: 2, head: 4 }],
        primary: 0,
    };
    for (mode, expected) in [("normal", (2, 0)), ("insert", (0, 1))] {
        assert_eq!(
            render(
                &lines,
                &TextViewport {
                    mode,
                    selection: Some(&selection),
                    ..viewport()
                }
            )
            .1,
            Some(expected)
        );
    }
}

#[test]
fn a_truncated_fragment_does_not_display_a_cursor_at_its_right_edge() {
    let mut fragment = line(0, 0, "ab");
    fragment.end_of_line = false;
    let selection = ViewSelection::Text {
        ranges: vec![TextRange { anchor: 2, head: 2 }],
        primary: 0,
    };
    assert_eq!(
        render(
            &[fragment],
            &TextViewport {
                selection: Some(&selection),
                ..viewport()
            }
        )
        .1,
        None
    );
}
