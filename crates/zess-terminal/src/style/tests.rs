use super::*;
use crate::{TerminalRow, presentation::ChangedLine};

#[test]
fn diff_contrast_lifts_muted_text_without_flattening_the_theme() {
    use perceive_color::{Color, apca::apca_contrast};
    use zess_ui::Span;

    let rgb = |red, green, blue| StyleColor::Rgb { red, green, blue };
    let color = |value| {
        let Some(StyleColor::Rgb { red, green, blue }) = value else {
            panic!("the diff uses a true-color palette")
        };
        Color::from_srgb8(red, green, blue)
    };
    let comment = TextStyle {
        foreground: Some(rgb(93, 99, 111)),
        attributes: vec![StyleAttribute::Italic],
        ..TextStyle::default()
    };
    let mut styles = HashMap::from([("comment".into(), comment.clone())]);
    for (role, background, light_text) in [
        ("diff.added", rgb(40, 59, 55), true),
        ("diff.deleted", rgb(62, 52, 59), true),
        ("diff.added.word", rgb(42, 84, 58), true),
        ("diff.deleted.word", rgb(104, 15, 32), true),
        ("diff.added.staged", rgb(224, 237, 220), false),
        ("diff.deleted.word.staged", rgb(250, 196, 209), false),
    ] {
        styles.insert(
            role.into(),
            TextStyle {
                background: Some(background),
                ..TextStyle::default()
            },
        );
        let contrast = std::cell::RefCell::default();
        let row = TerminalRow::new(None, &styles, &contrast);
        let span = Span {
            text: "changed".into(),
            style: "comment.line".into(),
            base_style: Some(role.into()),
        };
        let resolved = row.style(&span);
        assert_eq!(resolved.background, Some(background));
        assert_eq!(resolved.attributes, comment.attributes);
        let lc = apca_contrast(color(resolved.foreground), color(resolved.background));
        assert_eq!(lc.is_sign_negative(), light_text, "{role}: {lc}");
        let original = apca_contrast(color(comment.foreground), color(Some(background))).abs();
        if original >= 45.0 {
            assert_eq!(resolved.foreground, comment.foreground, "{role}");
        } else {
            assert!(lc.abs() > original && lc.abs() < 45.0, "{role}: {lc}");
        }
        assert_eq!(
            row.style(&Span {
                base_style: None,
                ..span
            }),
            comment
        );
    }
}

#[test]
fn diff_contrast_softens_only_shared_text_and_preserves_gutters_and_overlays() {
    use zess_ui::Span;

    let tint = StyleColor::Rgb {
        red: 40,
        green: 59,
        blue: 55,
    };
    let gray = StyleColor::Rgb {
        red: 93,
        green: 99,
        blue: 111,
    };
    let foreground = StyleColor::Rgb {
        red: 172,
        green: 178,
        blue: 190,
    };
    let style = |foreground, background| TextStyle {
        foreground,
        background,
        ..TextStyle::default()
    };
    let styles = HashMap::from([
        ("diff.added".into(), style(None, Some(tint))),
        ("keyword".into(), style(Some(foreground), None)),
        ("added".into(), style(Some(gray), None)),
        ("added.marker".into(), style(Some(gray), None)),
        (JUMP_LABEL_STYLE.into(), style(Some(gray), None)),
        ("ui.background".into(), style(None, Some(tint))),
        ("function".into(), style(Some(gray), Some(tint))),
        ("diff.deleted".into(), style(None, None)),
        ("comment".into(), style(Some(gray), None)),
        ("variable".into(), style(Some(StyleColor::Indexed(6)), None)),
    ]);
    let contrast = std::cell::RefCell::default();
    let row = TerminalRow::new(None, &styles, &contrast);
    for (role, foreground) in [
        ("keyword", foreground),
        ("added", gray),
        ("added.marker", gray),
        (JUMP_LABEL_STYLE, gray),
        ("function", gray),
        ("variable", StyleColor::Indexed(6)),
    ] {
        let span = Span {
            text: "a".into(),
            style: role.into(),
            base_style: Some("diff.added".into()),
        };
        assert_eq!(
            row.style(&span),
            style(Some(foreground), Some(tint)),
            "{role}"
        );
    }
    let source = |syntax: &str, role: &str| {
        row.style(&Span {
            text: "a".into(),
            style: syntax.into(),
            base_style: Some(role.into()),
        })
    };
    let shared = source("keyword", "diff.added.shared");
    let Some(StyleColor::Rgb { red, green, blue }) = shared.foreground else {
        panic!("the keyword should keep its syntax color")
    };
    assert!(red < 172 && green < 178 && blue < 190);
    assert_eq!(shared.background, Some(tint));
    assert_eq!(
        source("comment", "diff.added.shared"),
        source("comment", "diff.added")
    );
    let untinted = Span {
        text: "a".into(),
        style: "comment".into(),
        base_style: Some("diff.deleted".into()),
    };
    assert_eq!(row.style(&untinted), style(Some(gray), Some(tint)));
}

#[test]
fn word_jump_labels_use_their_own_colors_on_changed_lines() {
    use zess_ui::{FrameRow, Span};

    let tint = StyleColor::Indexed(52);
    let styles = HashMap::from([(
        "diff.deleted".into(),
        TextStyle {
            background: Some(tint),
            ..TextStyle::default()
        },
    )]);
    let mut spans = vec![
        Span {
            text: "aa".into(),
            style: "ui.virtual.jump-label".into(),
            base_style: None,
        },
        Span {
            text: "pha".into(),
            style: "keyword".into(),
            base_style: None,
        },
    ];
    ChangedLine::Deleted.with_marker(None).paint(&mut spans, 5);
    let row = FrameRow { spans };
    let contrast = std::cell::RefCell::default();
    let terminal = TerminalRow::new(Some(&row), &styles, &contrast);

    let label = terminal.style(&row.spans[0]);
    assert_eq!(label.foreground, Some(StyleColor::Indexed(0)));
    assert_eq!(label.background, Some(StyleColor::Indexed(11)));
    assert_eq!(terminal.style(&row.spans[1]).background, Some(tint));
}

#[test]
fn selected_rows_keep_semantic_foregrounds_and_attributes() {
    use std::collections::HashMap;
    use zess_ui::{FrameRow, Span};

    crossterm::style::force_color_output(true);
    let styles = HashMap::from([
        (
            "custom".into(),
            TextStyle {
                foreground: Some(StyleColor::Indexed(6)),
                background: Some(StyleColor::Indexed(52)),
                attributes: vec![StyleAttribute::Underline],
                removed_attributes: vec![StyleAttribute::Italic],
            },
        ),
        (
            "base".into(),
            TextStyle {
                foreground: Some(StyleColor::Indexed(9)),
                attributes: vec![StyleAttribute::Bold, StyleAttribute::Italic],
                ..TextStyle::default()
            },
        ),
    ]);
    let row = FrameRow {
        spans: vec![
            Span {
                text: "dir".into(),
                style: "selection.directory".into(),
                base_style: None,
            },
            Span {
                text: "cell".into(),
                style: "selection.custom".into(),
                base_style: Some("base".into()),
            },
            Span {
                text: "plain".into(),
                style: "selection.".into(),
                base_style: Some("base".into()),
            },
        ],
    };
    let mut output = Vec::new();
    let contrast = std::cell::RefCell::default();
    let row = TerminalRow::new(Some(&row), &styles, &contrast);
    row.write(&mut output, 0..row.fitted(12).0).unwrap();
    assert_eq!(
        output,
        concat!(
            "\x1b[0m\x1b[38;5;12m\x1b[48;5;8m\x1b[1mdir",
            "\x1b[0m\x1b[38;5;6m\x1b[48;5;8m\x1b[1m\x1b[4mcell",
            "\x1b[0m\x1b[38;5;9m\x1b[48;5;8m\x1b[1m\x1b[3mplain\x1b[0m"
        )
        .as_bytes()
    );
    let custom = resolve_in("custom", &styles);
    assert_eq!(custom.background, Some(StyleColor::Indexed(52)));
    assert_eq!(custom.attributes, [StyleAttribute::Underline]);
}

#[test]
fn explicit_selected_styles_override_the_composed_default() {
    let styles = std::collections::HashMap::from([
        (
            "git.added".into(),
            TextStyle {
                foreground: Some(StyleColor::Indexed(2)),
                ..TextStyle::default()
            },
        ),
        (
            "selection.git.added".into(),
            TextStyle {
                foreground: Some(StyleColor::Indexed(3)),
                background: Some(StyleColor::Indexed(4)),
                attributes: vec![StyleAttribute::Italic],
                ..TextStyle::default()
            },
        ),
    ]);
    assert_eq!(
        resolve_in("selection.git.added", &styles),
        styles["selection.git.added"]
    );
}

#[test]
fn headings_use_readable_upright_text() {
    let style = resolve("ui.heading");
    assert_eq!(style.foreground, Some(StyleColor::Indexed(15)));
    assert_eq!(style.attributes, [StyleAttribute::Bold]);
}

#[test]
fn comment_roles_are_upright_in_the_default_style_and_respect_explicit_italics() {
    let default_styles = HashMap::new();
    let configured_styles = HashMap::from([(
        "comment".into(),
        TextStyle {
            attributes: vec![StyleAttribute::Italic],
            ..TextStyle::default()
        },
    )]);
    for role in [
        "comment.line",
        "comment.line.documentation",
        "comment.block.documentation",
    ] {
        let default = resolve_in(role, &default_styles);
        assert_eq!(default.foreground, Some(StyleColor::Indexed(8)));
        assert!(default.attributes.is_empty(), "{role}");
        assert_eq!(
            resolve_in(role, &configured_styles).attributes,
            [StyleAttribute::Italic]
        );
    }
}

#[test]
fn configured_attributes_do_not_leak_into_the_next_span() {
    crossterm::style::force_color_output(true);
    let mut output = Vec::new();
    apply(
        &mut output,
        &TextStyle {
            foreground: Some(StyleColor::Rgb {
                red: 170,
                green: 187,
                blue: 204,
            }),
            background: Some(StyleColor::Indexed(52)),
            attributes: vec![StyleAttribute::Bold, StyleAttribute::Reverse],
            ..TextStyle::default()
        },
    )
    .unwrap();
    apply(&mut output, &resolve("")).unwrap();
    assert_eq!(
        output,
        b"\x1b[0m\x1b[38;2;170;187;204m\x1b[48;5;52m\x1b[1m\x1b[7m\x1b[0m\x1b[39m\x1b[49m"
    );
}

#[test]
fn spans_inherit_the_status_background_until_their_role_overrides_it() {
    use std::collections::HashMap;
    use zess_ui::{FrameRow, Span};

    crossterm::style::force_color_output(true);
    for (base, background) in [("status", "62;66;78"), ("status.inactive", "37;40;48")] {
        let styles = HashMap::from([
            (
                "git.added".into(),
                TextStyle {
                    foreground: Some(StyleColor::Indexed(2)),
                    ..TextStyle::default()
                },
            ),
            (
                "git.deleted".into(),
                TextStyle {
                    foreground: Some(StyleColor::Indexed(1)),
                    background: Some(StyleColor::Default),
                    ..TextStyle::default()
                },
            ),
        ]);
        let row = FrameRow {
            spans: vec![
                Span {
                    text: "+12".into(),
                    style: "git.added".into(),
                    base_style: Some(base.into()),
                },
                Span {
                    text: "-3".into(),
                    style: "git.deleted".into(),
                    base_style: Some(base.into()),
                },
                Span {
                    text: " NOR ".into(),
                    style: "status.normal".into(),
                    base_style: Some(base.into()),
                },
                Span {
                    text: "next".into(),
                    style: String::new(),
                    base_style: None,
                },
            ],
        };
        let mut output = Vec::new();
        let contrast = std::cell::RefCell::default();
        let row = TerminalRow::new(Some(&row), &styles, &contrast);
        row.write(&mut output, 0..row.fitted(30).0).unwrap();
        assert_eq!(
            output,
            format!(
                concat!(
                    "\x1b[0m\x1b[38;5;2m\x1b[48;2;{background}m+12",
                    "\x1b[0m\x1b[38;5;1m\x1b[49m-3",
                    "\x1b[0m\x1b[38;5;0m\x1b[48;5;14m\x1b[1m NOR ",
                    "\x1b[0m\x1b[39m\x1b[49mnext\x1b[0m",
                ),
                background = background
            )
            .as_bytes()
        );
    }
}

#[test]
fn popup_secondary_text_and_selected_matches_keep_their_backgrounds() {
    let popup = resolve("popup");
    let secondary = resolve("popup.secondary");
    let selection = resolve("selection");
    assert_eq!(selection.foreground, Some(StyleColor::Indexed(15)));
    let selected_match = resolve("selection.match");
    assert_eq!(secondary.background, popup.background);
    assert_ne!(secondary.foreground, popup.foreground);
    assert_eq!(selected_match.background, selection.background);
    assert_ne!(selected_match.foreground, selection.foreground);
}

#[test]
fn diff_selection_markers_keep_their_style_separate_from_the_text() {
    use std::collections::HashMap;
    use zess_ui::Span;

    crossterm::style::force_color_output(true);
    let styles = HashMap::from([
        (
            "diff.added".into(),
            TextStyle {
                foreground: Some(StyleColor::Indexed(2)),
                background: Some(StyleColor::Indexed(52)),
                attributes: vec![StyleAttribute::Bold],
                ..TextStyle::default()
            },
        ),
        (
            "diff.selection".into(),
            TextStyle {
                foreground: Some(StyleColor::Indexed(6)),
                ..TextStyle::default()
            },
        ),
    ]);
    let row = crate::presentation::DiffRowLayout::new(8, None, None).render(
        vec![Span {
            text: "change".into(),
            style: "diff.added".into(),
            base_style: None,
        }],
        "",
        None,
        None,
        0,
        true,
    );
    let mut output = Vec::new();
    let contrast = std::cell::RefCell::default();
    let row = TerminalRow::new(Some(&row), &styles, &contrast);
    row.write(&mut output, 0..row.fitted(8).0).unwrap();
    assert_eq!(
        output,
        concat!(
            "\x1b[0m\x1b[38;5;6m\x1b[49m▏",
            "\x1b[0m\x1b[38;5;2m\x1b[48;5;52m\x1b[1mchange",
            "\x1b[0m\x1b[38;5;6m\x1b[49m▕\x1b[0m",
        )
        .as_bytes()
    );
}
