use zess_plugin::command_menu::{CompletionDirection, complete_command};
use zess_protocol::{CommandAction, CommandOutcome, CommandTarget, ServerMessage, SessionDelta};
use zess_ui::StyleColor;

use super::*;

const fn rgb(red: u8, green: u8, blue: u8) -> StyleColor {
    StyleColor::Rgb { red, green, blue }
}

#[test]
fn the_published_command_catalog_completes_available_theme_names() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let message = ServerMessage::Bindings(session.binding_catalog());
    let message = serde_json::to_vec(&message).unwrap();
    let ServerMessage::Bindings(bindings) = serde_json::from_slice(&message).unwrap() else {
        panic!("expected the binding catalog");
    };

    for (prefix, expected) in [
        ("theme catppuccin-l", "theme catppuccin-latte"),
        ("theme catppuccin-f", "theme catppuccin-frappe"),
        ("theme catppuccin-ma", "theme catppuccin-macchiato"),
        ("theme catppuccin-mo", "theme catppuccin-mocha"),
        ("theme ze", "theme zed-one-dark"),
        ("theme def", "theme default"),
    ] {
        let mut text = prefix.to_owned();
        let mut completion = None;
        complete_command(
            &bindings.commands,
            CommandContext::default(),
            &mut text,
            &mut completion,
            CompletionDirection::Next,
            80,
        );
        assert_eq!(text, expected);
        session.command(&text).unwrap();
    }
}

#[test]
fn every_builtin_theme_defines_the_wrap_indicator_role() {
    for theme in Theme::ALL {
        let (styles, _) = theme.palette(None);
        assert!(
            styles.contains_key(zess_ui::WRAP_INDICATOR_STYLE),
            "{}",
            theme.name()
        );
    }
}

#[test]
fn theme_commands_publish_the_selected_palette_and_restore_the_default() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let mut terminal = session.snapshot();
    let default_styles = terminal.styles.clone();
    let target = CommandTarget::Document {
        buffer_id: terminal.workspace.current.unwrap(),
    };

    for (name, red, green, blue) in [
        ("catppuccin-latte", 239, 241, 245),
        ("catppuccin-frappe", 48, 52, 70),
        ("catppuccin-macchiato", 36, 39, 58),
        ("catppuccin-mocha", 30, 30, 46),
        ("zed-one-dark", 40, 44, 51),
    ] {
        let outcome = session.begin_operation(
            name,
            &CommandAction::SetTheme {
                target: target.clone(),
                name: name.into(),
            },
        );
        assert!(
            matches!(outcome, Some(CommandOutcome::Message { message }) if message == format!("Theme: {name}"))
        );

        SessionDelta::between(&terminal, &session.snapshot()).apply(&mut terminal);
        assert_eq!(
            terminal.styles["ui.background"].background,
            Some(StyleColor::Rgb { red, green, blue })
        );
    }

    session.command("theme").unwrap();
    let listing = &session.client_state.status.message;
    assert!(listing.contains("Theme: zed-one-dark"));
    assert!(listing.contains(
        "default, catppuccin-latte, catppuccin-frappe, catppuccin-macchiato, catppuccin-mocha, zed-one-dark"
    ));

    let error = session.command("theme missing").unwrap_err().to_string();
    assert!(error.contains("Unknown theme \"missing\""), "{error}");
    assert_eq!(session.snapshot().styles, terminal.styles);

    session.command("theme default").unwrap();
    SessionDelta::between(&terminal, &session.snapshot()).apply(&mut terminal);
    assert_eq!(terminal.styles, default_styles);
}

#[test]
fn configured_theme_is_applied_on_startup_and_tracks_configuration_reload() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        "configure\n  editor\n    theme \"zed-one-dark\"\n",
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();

    assert_eq!(
        session.snapshot().styles["ui.background"].background,
        Some(rgb(40, 44, 51))
    );

    fs::write(
        &config,
        "configure\n  editor\n    theme \"catppuccin-mocha\"\n",
    )
    .unwrap();
    session.command("config-reload").unwrap();
    assert_eq!(
        session.snapshot().styles["ui.background"].background,
        Some(rgb(30, 30, 46))
    );

    fs::write(&config, "").unwrap();
    session.command("config-reload").unwrap();
    session.command("theme").unwrap();
    assert!(
        session
            .client_state
            .status
            .message
            .starts_with("Theme: default")
    );
}

#[test]
fn manually_selected_default_theme_survives_configuration_reload() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        "configure\n  editor\n    theme \"zed-one-dark\"\n",
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    session.command("theme default").unwrap();

    fs::write(
        &config,
        "configure\n  editor\n    theme \"catppuccin-mocha\"\n",
    )
    .unwrap();
    session.command("config-reload").unwrap();
    session.command("theme").unwrap();

    assert!(
        session
            .client_state
            .status
            .message
            .starts_with("Theme: default")
    );
}

#[test]
fn staged_diff_backgrounds_are_subtler_and_keep_word_highlights_in_every_theme() {
    for theme in Theme::ALL {
        let (styles, _) = theme.palette(None);
        let background = styles
            .get("ui.background")
            .and_then(|style| style.background)
            .unwrap_or(StyleColor::Rgb {
                red: 0,
                green: 0,
                blue: 0,
            });
        let StyleColor::Rgb { red, green, blue } = background else {
            panic!("the built-in theme should have an RGB background");
        };
        let distance = |role: &str| {
            let Some(StyleColor::Rgb {
                red: r,
                green: g,
                blue: b,
            }) = styles[role].background
            else {
                panic!("{role} should have an RGB background");
            };
            u16::from(red.abs_diff(r)) + u16::from(green.abs_diff(g)) + u16::from(blue.abs_diff(b))
        };
        for role in ["diff.added", "diff.deleted"] {
            let staged = distance(&format!("{role}.staged"));
            if !matches!(theme, Theme::Default) {
                let gutter = distance(&format!("{role}.gutter.staged"));
                assert!(
                    gutter > 0 && gutter < distance(&format!("{role}.gutter")),
                    "{} {role} gutter",
                    theme.name()
                );
            }
            let word = distance(&format!("{role}.word.staged"));
            assert!(
                staged > 0 && staged < distance(role),
                "{} {role}",
                theme.name()
            );
            assert!(word > staged, "{} {role}", theme.name());
            let unstaged_word = distance(&format!("{role}.word"));
            if matches!(theme, Theme::ZedOneDark) {
                assert_eq!(word, unstaged_word);
            } else {
                assert!(word < unstaged_word, "{} {role}", theme.name());
            }
        }
    }
}

#[test]
fn one_dark_tints_diff_lines_and_markers_with_its_git_colors() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.command("theme zed-one-dark").unwrap();
    let styles = session.snapshot().styles;

    for (line, marker, background, foreground) in [
        (
            "diff.added",
            "added.marker",
            rgb(40, 59, 55),
            rgb(39, 166, 87),
        ),
        (
            "diff.deleted",
            "deleted.marker",
            rgb(62, 52, 59),
            rgb(224, 108, 118),
        ),
        (
            "diff.added.staged",
            "added.marker.staged",
            rgb(40, 51, 53),
            rgb(40, 81, 62),
        ),
        (
            "diff.deleted.staged",
            "deleted.marker.staged",
            rgb(51, 48, 55),
            rgb(95, 63, 71),
        ),
    ] {
        assert_eq!(styles[line].background, Some(background), "{line}");
        assert_eq!(styles[marker].foreground, Some(foreground), "{marker}");
    }
    assert_eq!(styles["diff.added.word"].background, Some(rgb(42, 84, 58)));
    assert_eq!(
        styles["diff.deleted.word"].background,
        Some(rgb(104, 15, 32))
    );
}

#[test]
fn selected_git_rows_use_the_configured_background_and_keep_file_colors() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        "configure\n  theme zed-one-dark selection\n    bg 79\n  theme zed-one-dark ui.row.selected\n    bg 81\n  theme zed-one-dark git.added\n    fg 82\n  theme zed-one-dark selection.git.deleted\n    fg 83\n  theme catppuccin-mocha selection\n    bg 84\n  theme catppuccin-mocha ui.row.selected\n    fg 85\n",
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    for (theme, background) in [("zed-one-dark", 81), ("catppuccin-mocha", 84)] {
        session.command(&format!("theme {theme}")).unwrap();
        let styles = session.snapshot().styles;
        for role in [
            "ui.row.selected",
            "selection.git.added",
            "selection.git.deleted",
        ] {
            assert_eq!(
                styles[role].background,
                Some(StyleColor::Indexed(background)),
                "{theme} {role}"
            );
        }
        assert_eq!(
            styles["selection.git.added"].foreground,
            styles["git.added"].foreground
        );
        if theme == "zed-one-dark" {
            assert_eq!(
                styles["selection.git.deleted"].foreground,
                Some(StyleColor::Indexed(83))
            );
        }
    }
}

#[test]
fn the_default_theme_uses_the_terminal_background_for_staged_colors() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let snapshot = session.snapshot();
    let context = &snapshot.theme_style_context;

    assert_eq!(
        snapshot.styles["diff.added.staged"].background,
        Some(rgb(15, 28, 20))
    );
    assert_eq!(
        snapshot.styles["deleted.marker.staged"].foreground,
        Some(rgb(127, 41, 47))
    );

    for (background, line, marker) in [
        ([32, 64, 96], Some(rgb(31, 60, 68)), Some(rgb(143, 73, 95))),
        ([255; 3], Some(rgb(142, 156, 147)), Some(rgb(255, 169, 174))),
    ] {
        let mut styles = snapshot.styles.clone();
        context.terminal_blends.apply(&mut styles, background);
        assert_eq!(styles["diff.added.staged"].background, line);
        assert_eq!(styles["deleted.marker.staged"].foreground, marker);
        for (change, index) in [("added", 10), ("deleted", 9)] {
            assert_eq!(
                styles[&format!("diff.{change}.gutter")].background,
                Some(StyleColor::Indexed(index))
            );
            assert_eq!(
                styles[&format!("diff.{change}.gutter.staged")].background,
                styles[&format!("{change}.marker.staged")].foreground
            );
        }
    }
}

#[test]
fn configured_colors_determine_each_staged_channel_unless_explicitly_overridden() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r##"configure
  theme default diff.added
    bg "#304050"
  theme default diff.added.staged
    fg 231
  theme default diff.added.word
    bg "#405060"
  theme default diff.added.gutter
    bg "#304050"
  theme default diff.deleted.gutter.staged
    bg 72
  theme default diff.deleted
    bg "#506070"
  theme default diff.deleted.word.staged
    bg 81
  theme default added.marker
    fg "#90a0b0"
  theme default added.marker.staged
    bg 9
  theme default deleted.marker.staged
    fg "#ffffff"
"##,
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    let snapshot = session.snapshot();
    let bindings = session.binding_catalog();
    let theme = &bindings.themes["default"];
    let mut preview = snapshot
        .theme_style_context
        .styles(theme.palette.clone(), Some(&theme.overrides));
    let mut active = snapshot.styles;
    let background = [0x10, 0x20, 0x30];
    theme.terminal_blends.apply(&mut preview, background);
    snapshot
        .theme_style_context
        .terminal_blends
        .apply(&mut active, background);
    assert_eq!(preview, active);

    assert_eq!(
        preview["diff.added.staged"].foreground,
        Some(StyleColor::Indexed(231))
    );
    for (role, color) in [
        ("diff.added.staged", rgb(32, 48, 64)),
        ("diff.added.word.staged", rgb(40, 56, 72)),
        ("diff.added.gutter.staged", rgb(32, 48, 64)),
        ("diff.deleted.gutter.staged", StyleColor::Indexed(72)),
        ("diff.deleted.staged", rgb(48, 64, 80)),
        ("diff.deleted.word.staged", StyleColor::Indexed(81)),
        ("added.marker.staged", StyleColor::Indexed(9)),
    ] {
        assert_eq!(preview[role].background, Some(color), "{role}");
    }
    assert_eq!(
        preview["added.marker.staged"].foreground,
        Some(rgb(80, 96, 112))
    );
    assert_eq!(
        preview["deleted.marker.staged"].foreground,
        Some(rgb(255, 255, 255))
    );
}

#[test]
fn configured_backgrounds_make_staged_colors_independent_of_the_terminal_after_reload() {
    let fixture = Fixture::new();
    let config = fixture.write("config.w", "");
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    fs::write(
        &config,
        "configure\n  theme default ui.background\n    bg 81\n  theme catppuccin-latte ui.background\n    bg 81\n  theme catppuccin-latte diff.added\n    bg 29\n  theme catppuccin-mocha ui.background\n    bg \"#102030\"\n  theme catppuccin-mocha diff.added\n    bg \"#304050\"\n  theme zed-one-dark ui.background\n    bg \"#102030\"\n  theme zed-one-dark diff.added\n    bg \"#304050\"\n",
    )
    .unwrap();
    session.command("config-reload").unwrap();
    let bindings = session.binding_catalog();
    for (name, background, expected) in [
        ("default", StyleColor::Indexed(81), rgb(15, 28, 20)),
        (
            "catppuccin-latte",
            StyleColor::Indexed(81),
            rgb(224, 234, 228),
        ),
        ("catppuccin-mocha", rgb(16, 32, 48), rgb(32, 48, 64)),
        ("zed-one-dark", rgb(16, 32, 48), rgb(32, 48, 64)),
    ] {
        session.command(&format!("theme {name}")).unwrap();
        let snapshot = session.snapshot();
        let theme = &bindings.themes[name];
        assert!(theme.terminal_blends.is_empty());
        assert!(snapshot.theme_style_context.terminal_blends.is_empty());
        let preview = snapshot
            .theme_style_context
            .styles(theme.palette.clone(), Some(&theme.overrides));
        assert_eq!(preview, snapshot.styles);
        assert_eq!(preview["ui.background"].background, Some(background));
        assert_eq!(
            preview["diff.added.staged"].background,
            Some(expected),
            "{name}"
        );
    }
}

#[test]
fn configured_diff_colors_follow_the_active_theme_and_configuration_reload() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r##"configure
  theme default diff.added
    bg "#28394b"
  theme default diff.added
    fg 231
  theme default diff.added.gutter
    bg 81
  theme default diff.deleted
    fg "#f1abab"
  theme default diff.deleted.gutter
    bg "#9d4279"
  theme default diff.deleted.selected
    bg "#713865"
  theme catppuccin-latte diff.added
    bg "#242c46"
"##,
    );
    let defaults = fixture.session(&[]).snapshot().styles;
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();

    let mut terminal = session.snapshot();
    assert_eq!(
        terminal.styles["diff.added"].foreground,
        Some(StyleColor::Indexed(231))
    );
    for (scope, color) in [
        ("diff.added", rgb(0x28, 0x39, 0x4b)),
        ("diff.added.gutter", StyleColor::Indexed(81)),
        (
            "diff.deleted.gutter",
            StyleColor::Rgb {
                red: 0x9d,
                green: 0x42,
                blue: 0x79,
            },
        ),
        (
            "diff.deleted.selected",
            StyleColor::Rgb {
                red: 0x71,
                green: 0x38,
                blue: 0x65,
            },
        ),
    ] {
        assert_eq!(terminal.styles[scope].background, Some(color), "{scope}");
    }
    assert_eq!(
        terminal.styles["diff.deleted"].foreground,
        Some(StyleColor::Rgb {
            red: 0xf1,
            green: 0xab,
            blue: 0xab
        })
    );
    assert_eq!(
        terminal.styles["diff.deleted"].background,
        defaults["diff.deleted"].background
    );

    let bindings = session.binding_catalog();
    let latte = &bindings.themes["catppuccin-latte"];
    let preview = terminal
        .theme_style_context
        .styles(latte.palette.clone(), Some(&latte.overrides));
    session.command("theme catppuccin-latte").unwrap();
    SessionDelta::between(&terminal, &session.snapshot()).apply(&mut terminal);
    assert_eq!(terminal.styles, preview);
    assert_eq!(
        terminal.styles["diff.added"].background,
        Some(StyleColor::Rgb {
            red: 0x24,
            green: 0x2c,
            blue: 0x46
        })
    );
    assert_eq!(terminal.styles["diff.added"].foreground, None);
    assert_eq!(
        terminal.styles["diff.added.gutter"].background,
        terminal.styles["git.added"].foreground
    );

    fs::write(
        &config,
        "configure\n  theme catppuccin-latte diff.added\n    bg 29\n",
    )
    .unwrap();
    session.command("config-reload").unwrap();
    SessionDelta::between(&terminal, &session.snapshot()).apply(&mut terminal);
    assert_eq!(
        terminal.styles["diff.added"].background,
        Some(StyleColor::Indexed(29))
    );
    session.command("theme default").unwrap();
    assert_eq!(session.snapshot().styles, defaults);
}

#[test]
fn invalid_theme_configuration_preserves_the_active_colors() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        "configure\n  theme default diff.added\n    bg 29\n",
    )
    .unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    let previous = session.snapshot().styles;

    for (configuration, diagnostic) in [
        (
            "configure\n  theme missing diff.added\n    bg 81\n",
            "unknown theme \"missing\"",
        ),
        (
            "configure\n  editor\n    theme \"missing\"\n",
            "unknown theme \"missing\"",
        ),
        (
            "configure\n  theme default diff.added\n    foreground 81\n",
            "use fg or bg",
        ),
        (
            "configure\n  theme default diff.added\n    bg 256\n",
            "0 to 255",
        ),
        (
            "configure\n  theme default diff.added\n    bg \"#abcd\"\n",
            "#RRGGBB",
        ),
    ] {
        fs::write(&config, configuration).unwrap();
        let error = session.command("config-reload").unwrap_err();
        assert!(format!("{error:#}").contains(diagnostic), "{error:#}");
        assert_eq!(session.snapshot().styles, previous);
    }
}
