use super::*;

#[test]
fn the_binding_catalog_carries_stack_and_git_placement_overrides() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r#"configure
  stack-manager
    placement "down"
  git
    sidebar-side "up"
    split-direction "left"
"#,
    );
    let session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    let catalog = session.binding_catalog();
    assert_eq!(
        catalog.status.view_options["stack-manager"]["placement"],
        "down"
    );
    assert_eq!(catalog.status.view_options["git"]["sidebar-side"], "up");
    assert_eq!(
        catalog.status.view_options["git"]["split-direction"],
        "left"
    );
}

#[test]
fn stack_manager_help_distinguishes_delete_ranges_and_respects_mode_overrides() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r#"configure
  keys stack-manager normal
    ("d" "d") "delete-without-yank"
  keys stack-manager (normal select)
    ("m" "t") (list "stack.move-to" "1")
"#,
    );
    let session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    let mut catalog = session.binding_catalog();
    let keymap = catalog.bind_keymap(&session.identities);
    let scopes = ["global", "data", "stack-manager"];
    let context = CommandContext {
        scopes: &scopes.map(|name| session.identities.intern_scope(name)),
        buffer_kind: Some("stack-manager"),
        ..Default::default()
    };
    assert_eq!(
        catalog.commands.resolve_command_line("sm").unwrap().id,
        "stack.open-manager"
    );
    for command in [
        "stack.move-to",
        "stack.split-left",
        "yank",
        "undo",
        "redo",
        "stack.undo",
        "stack.redo",
        "data.select-all",
        "data.select",
    ] {
        assert!(
            catalog
                .commands
                .resolve_command_line(command)
                .unwrap()
                .available_in(context)
        );
    }

    for mode in ["normal", "select"] {
        for (key, command) in [("u", "stack.undo"), ("U", "stack.redo")] {
            assert!(matches!(
                keymap.resolve(&scopes, mode, &[key.into()]),
                KeyResolution::Command(actual) if actual == command
            ));
        }
    }

    let entries = zess_plugin::command_menu::binding_entries(
        &catalog.commands,
        keymap.effective_bindings(&scopes, "normal"),
        context,
        &["d".into()],
    );
    assert_eq!(
        entries,
        [
            (
                "a".into(),
                "Yank and delete layers above the selection".into()
            ),
            (
                "b".into(),
                "Yank and delete layers below the selection".into()
            ),
            ("d".into(), "Delete selected layers without yanking".into()),
        ]
    );
    assert!(matches!(
        keymap.resolve(&scopes, "select", &["d".into()]),
        KeyResolution::Command("delete")
    ));
    let moves = zess_plugin::command_menu::binding_entries(
        &catalog.commands,
        keymap.effective_bindings(&scopes, "select"),
        context,
        &["m".into()],
    );
    assert!(moves.contains(&("t".into(), "Move selected layers to row 1".into())));
}

#[test]
fn file_yank_bindings_are_exported_in_both_modes() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let mut catalog = session.binding_catalog();
    let keymap = catalog.bind_keymap(&session.identities);
    let context = CommandContext {
        scopes: &["global", "data", "files"].map(|name| keymap.identities().intern_scope(name)),
        buffer_kind: Some("files"),
        ..Default::default()
    };
    for mode in ["normal", "select"] {
        let mode = keymap.identities().intern_mode(mode);
        assert!(matches!(
            keymap.resolve_ids(context.scopes, mode, &["C-y".into(), "C-n".into()]),
            KeyResolution::Command("files.yank-name")
        ));
        for prefix in ["y", "C-y"] {
            let entries = zess_plugin::command_menu::binding_entries(
                &catalog.commands,
                keymap.which_key_bindings(context.scopes, mode, &[prefix.into()], context.scopes),
                context,
                &[prefix.into()],
            );
            assert_eq!(
                entries,
                [
                    ("a".into(), "Yank absolute paths".into()),
                    ("d".into(), "Yank file diffs".into()),
                    ("f".into(), "Yank file contents".into()),
                    ("n".into(), "Yank file names".into()),
                    ("p".into(), "Yank relative paths".into()),
                ]
            );
        }
    }
}

#[test]
fn keys_for_a_command_and_its_alias_share_one_help_row() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r#"configure
  aliases
    "focus-left-alias" "focus-left"
  keys text normal
    "F5" "focus-left"
    "F6" "focus-left-alias" (hide-in-which-key #t)
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    session.command("help").unwrap();
    let rows = &session.client_state.views[&session.client_state.focus]
        .location
        .display
        .rows;
    let bindings = rows
        .iter()
        .map(|row| row.id.as_str())
        .filter(|keys| keys.split(", ").any(|key| matches!(key, "F5" | "F6")))
        .collect::<Vec<_>>();
    assert_eq!(bindings, ["F5, F6"]);
}

#[test]
fn renamed_commands_only_resolve_under_their_current_names() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let catalog = session.binding_catalog();
    for (old, current) in [
        ("git-commit-files.back", "git.commit-files.back"),
        ("git-history.preview", "git.history.preview"),
        ("git-sidebar.open", "git.sidebar.open"),
        (
            "git-project-diff.toggle-fold",
            "git.project-diff.toggle-fold",
        ),
        ("git-diff.stage-hunk", "git.diff.stage-hunk"),
        ("diff.hunk-previous", "git.goto_prev_hunk"),
        ("session-manager", "session.manager.open"),
        ("workspace-search", "workspace.search.open"),
        ("copy-relative-path-with-location", "copy-location"),
    ] {
        assert!(catalog.commands.resolve(old).is_none(), "{old}");
        assert!(
            catalog.commands.resolve_command_line(old).is_none(),
            "{old}"
        );
        assert_eq!(
            catalog
                .commands
                .resolve_command_line(current)
                .map(|command| command.id.as_str()),
            Some(current),
        );
    }
}

#[test]
fn git_command_candidates_follow_the_focused_sidebar_or_diff() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let catalog = session.binding_catalog();
    let sidebar_scopes = &[
        "global",
        "data",
        "multi-buffer",
        "git-sidebar",
        "git-diff-layout",
    ][..];
    let diff_scopes = &[
        "global",
        "text",
        "git-diff-editor",
        "multi-buffer",
        "git-project-diff",
        "git-diff-layout",
    ][..];
    for (scopes, operation) in [
        (&["global", "text"][..], None),
        (&["global", "text", "git-diff-editor"][..], None),
        (
            &["global", "text", "git-diff-editor", "git-diff-layout"][..],
            None,
        ),
        (&["global", "data", "multi-buffer", "git-sidebar"][..], None),
        (sidebar_scopes, None),
        (sidebar_scopes, Some("git-sidebar-unstaged")),
        (sidebar_scopes, Some("git-sidebar-discard")),
        (sidebar_scopes, Some("git-sidebar-staged")),
        (diff_scopes, None),
        (diff_scopes, Some("git-hunk-unstaged")),
        (diff_scopes, Some("git-hunk-staged")),
        (diff_scopes, Some("git-hunk-deleted-file")),
    ] {
        let sidebar = scopes.contains(&"git-sidebar");
        let diff = scopes == diff_scopes;
        let layout = scopes.contains(&"git-diff-layout");
        let scope_ids = scopes
            .iter()
            .copied()
            .chain(operation)
            .map(|name| session.identities.intern_scope(name))
            .collect::<Vec<_>>();
        let context = CommandContext {
            scopes: &scope_ids,
            buffer_kind: sidebar.then_some("git-sidebar"),
            ..Default::default()
        };
        let candidates =
            zess_plugin::command_menu::command_candidates(&catalog.commands, context, "");
        for (name, expected) in [
            ("theme", true),
            ("outline", true),
            ("git.sidebar", true),
            ("git.sidebar.open", sidebar),
            (
                "git.sidebar.stage",
                operation == Some("git-sidebar-unstaged"),
            ),
            (
                "git.sidebar.unstage",
                operation == Some("git-sidebar-staged"),
            ),
            (
                "git.sidebar.discard",
                operation == Some("git-sidebar-discard"),
            ),
            ("git.diff.layout.toggle", layout),
            ("git.diff.layout.split", layout),
            ("git.diff.layout.unified", layout),
            ("git.diff.stage-hunk", diff),
            ("git.diff.unstage-hunk", diff),
            (
                "git.diff.restore-hunk",
                operation == Some("git-hunk-unstaged"),
            ),
            (
                "git.diff.restore-deleted-file",
                operation == Some("git-hunk-deleted-file"),
            ),
            ("git.project-diff.symbols", sidebar || diff),
        ] {
            assert_eq!(
                candidates.iter().any(|candidate| candidate.name == name),
                expected,
                "{scopes:?} {operation:?}: {name}"
            );
        }
    }
}

#[test]
fn git_keeps_a_global_leader_binding_unless_unmapped() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r#"configure
  keys global (normal select)
    ("space" "/") "help"
  keys git-sidebar normal
    ("space" "x") "git.sidebar.refresh"
  keys git-sidebar select
    ("space" "/") #f
"#,
    );
    let session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    let keymap = session.binding_catalog().bind_keymap(&session.identities);
    let scopes = &["global", "data", "git-sidebar"];
    let keys = vec!["space".into(), "/".into()];
    assert!(matches!(
        keymap.resolve(scopes, "normal", &keys),
        KeyResolution::Command("help")
    ));
    assert!(matches!(
        keymap.resolve(scopes, "normal", &["space".into(), "x".into()]),
        KeyResolution::Command("git.sidebar.refresh")
    ));
    assert!(matches!(
        keymap.resolve(&["global"], "select", &keys),
        KeyResolution::Command("help")
    ));
    assert!(matches!(
        keymap.resolve(scopes, "select", &keys),
        KeyResolution::Unbound
    ));
}

#[test]
fn jump_keys_preserve_local_tab_bindings() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let keymap = session.binding_catalog().bind_keymap(&session.identities);
    for mode in ["normal", "select"] {
        for (key, command) in [
            ("C-o", "jump-backward"),
            ("C-i", "jump-forward"),
            ("Tab", "jump-forward"),
        ] {
            assert!(matches!(
                keymap.resolve(&["global"], mode, &[key.into()]),
                KeyResolution::Command(actual) if actual == command
            ));
        }
        assert!(matches!(
            keymap.resolve(&["global", "data", "outline"], mode, &["Tab".into()]),
            KeyResolution::Command("outline.toggle")
        ));
    }
    for (scope, mode, command) in [
        ("text", "insert", "insert-tab"),
        ("minibuffer", "prompt", "prompt.complete-next"),
        ("files.find", "prompt", "data.move-down"),
    ] {
        assert!(matches!(
            keymap.resolve(&["global", scope], mode, &["Tab".into()]),
            KeyResolution::Command(actual) if actual == command
        ));
    }
}

#[test]
fn space_o_opens_outlines_and_space_s_opens_the_session_manager() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let keymap = session.binding_catalog().bind_keymap(&session.identities);
    let outline = ["space".into(), "o".into()];
    let session_manager = ["space".into(), "s".into()];
    let removed_binding = ["space".into(), "m".into()];
    for mode in ["normal", "select"] {
        let text = ["global", "text"];
        for scopes in [
            &text[..],
            &["global", "text", "git-gutter"],
            &["global", "text", "git-diff-editor"],
            &[
                "global",
                "text",
                "git-diff-editor",
                "multi-buffer",
                "git-project-diff",
            ],
        ] {
            assert!(matches!(
                keymap.resolve(scopes, mode, &outline),
                KeyResolution::Command("outline")
            ));
            assert!(matches!(
                keymap.resolve(scopes, mode, &session_manager),
                KeyResolution::Command("session.manager.open")
            ));
        }
        assert!(matches!(
            keymap.resolve(
                &["global", "data", "multi-buffer", "git-sidebar"],
                mode,
                &outline,
            ),
            KeyResolution::Command("outline")
        ));
        assert!(matches!(
            keymap.resolve(
                &["global", "data", "multi-buffer", "git-sidebar"],
                mode,
                &session_manager,
            ),
            KeyResolution::Command("session.manager.open")
        ));
        assert!(matches!(
            keymap.resolve(&["global"], mode, &removed_binding),
            KeyResolution::Unbound
        ));
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The keymap matrix compares inherited and Git-specific bindings against the same base scopes so changes in precedence are visible together."
)]
fn staging_keys_follow_the_focused_git_scope() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let keymap = session.binding_catalog().bind_keymap(&session.identities);
    let apply = ["space".into(), "a".into()];
    for mode in ["normal", "select"] {
        let base = ["global", "data"];
        assert!(matches!(
            keymap.resolve(&base, mode, &["Enter".into()]),
            KeyResolution::Unbound
        ));
        for (operation, commands) in [
            (None, [None; 3]),
            (
                Some("git-sidebar-unstaged"),
                [Some("git.sidebar.stage"), None, None],
            ),
            (
                Some("git-sidebar-discard"),
                [None, None, Some("git.sidebar.discard")],
            ),
            (
                Some("git-sidebar-staged"),
                [None, Some("git.sidebar.unstage"), None],
            ),
        ] {
            let mut sidebar = vec![
                "global",
                "filter-list",
                "data",
                "multi-buffer",
                "git-sidebar",
            ];
            sidebar.extend(operation);
            assert!(matches!(
                keymap.resolve(&sidebar, mode, &["Enter".into()]),
                KeyResolution::Command("git.sidebar.open")
            ));
            for (key, command) in ["a", "u", "r"].into_iter().zip(commands) {
                let direct = keymap.resolve(&sidebar, mode, &[key.into()]);
                let prefixed =
                    keymap.resolve(&sidebar, mode, &["space".into(), "g".into(), key.into()]);
                for binding in [direct, prefixed] {
                    match (binding, command) {
                        (KeyResolution::Command(resolved), Some(expected)) => {
                            assert_eq!(resolved, expected, "{sidebar:?} {mode}: {key}");
                        }
                        (KeyResolution::Unbound, None) => {}
                        _ => panic!("{sidebar:?} {mode}: unexpected resolution for {key}"),
                    }
                }
            }
            for key in ["s", "d", "t", "Tab", "Esc"] {
                let keys = [key.into()];
                match (
                    keymap.resolve(&sidebar, mode, &keys),
                    keymap.resolve(&base, mode, &keys),
                ) {
                    (KeyResolution::Command(resolved), KeyResolution::Command(inherited)) => {
                        assert_eq!(resolved, inherited, "{sidebar:?} {mode}: {key}");
                    }
                    (KeyResolution::Prefix, KeyResolution::Prefix)
                    | (KeyResolution::Unbound, KeyResolution::Unbound) => {}
                    _ => panic!("{sidebar:?} {mode}: {key} should follow the inherited binding"),
                }
            }
        }
        let text = ["global", "text"];
        for scopes in [
            &text[..],
            &["global", "text", "git-gutter"],
            &["global", "text", "git-diff-editor"],
            &["global", "preview", "diff", "git-diff"],
            &["global", "text", "preview", "git-diff", "diff-text"],
        ] {
            assert!(matches!(
                keymap.resolve(scopes, mode, &apply),
                KeyResolution::Unbound
            ));
        }
        assert!(matches!(
            keymap.resolve(
                &["global", "text", "git-diff-editor"],
                mode,
                &["space".into(), "u".into()],
            ),
            KeyResolution::Unbound
        ));
        for (scope, keys) in [
            (
                "git-project-diff",
                [
                    Some("git.diff.stage-hunk"),
                    Some("git.diff.unstage-hunk"),
                    None,
                    None,
                ],
            ),
            (
                "git-selection-unstaged",
                [
                    (mode == "normal").then_some("diff.apply-selection"),
                    None,
                    None,
                    None,
                ],
            ),
            (
                "git-selection-staged",
                [
                    None,
                    (mode == "normal").then_some("diff.apply-selection"),
                    None,
                    None,
                ],
            ),
            (
                "git-hunk-unstaged",
                [
                    Some("git.diff.stage-hunk"),
                    None,
                    Some("git.diff.restore-hunk"),
                    None,
                ],
            ),
            (
                "git-hunk-deleted-file",
                [
                    Some("git.diff.stage-hunk"),
                    None,
                    Some("git.diff.restore-deleted-file"),
                    None,
                ],
            ),
            (
                "git-hunk-staged",
                [None, Some("git.diff.unstage-hunk"), None, None],
            ),
            (
                "git-hunk-overlap",
                [None, None, Some("git.diff.restore-hunk"), None],
            ),
        ] {
            let scopes = ["global", scope];
            assert!(matches!(
                keymap.resolve(&scopes, mode, &["space".into(), "g".into()]),
                KeyResolution::Prefix
            ));
            for (key, command) in ["a", "u", "r", "w"].into_iter().zip(keys) {
                let resolved =
                    keymap.resolve(&scopes, mode, &["space".into(), "g".into(), key.into()]);
                match (resolved, command) {
                    (KeyResolution::Command(resolved), Some(expected)) => {
                        assert_eq!(resolved, expected, "{scope} {mode}: space g {key}");
                    }
                    (KeyResolution::Unbound, None) => {}
                    _ => panic!("{scope} {mode}: unexpected resolution for space g {key}"),
                }
            }
        }
    }
}

#[test]
fn bracket_prefix_hints_cover_the_effective_text_and_git_commands() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let mut catalog = session.binding_catalog();
    let keymap = catalog.bind_keymap(&session.identities);
    let scopes = ["global", "text", "git-gutter"];
    for mode in ["normal", "select"] {
        for (prefix, diagnostic, edge_diagnostic, newline, motion, edge_hunk, direction) in [
            (
                "[",
                "goto-prev-diagnostic",
                "goto-first-diagnostic",
                "add-newline-above",
                zess_plugin::HunkMotion::Previous,
                zess_plugin::HunkMotion::First,
                "previous",
            ),
            (
                "]",
                "goto-next-diagnostic",
                "goto-last-diagnostic",
                "add-newline-below",
                zess_plugin::HunkMotion::Next,
                zess_plugin::HunkMotion::Last,
                "next",
            ),
        ] {
            let bindings = keymap.effective_bindings(&scopes, mode);
            let hints = zess_plugin::command_menu::binding_entries(
                &catalog.commands,
                bindings,
                CommandContext {
                    scopes: &scopes.map(|name| keymap.identities().intern_scope(name)),
                    buffer_kind: None,
                    ..Default::default()
                },
                &[prefix.into()],
            );
            let commands = [
                ("d", diagnostic.to_owned()),
                ("D", edge_diagnostic.to_owned()),
                ("g", motion.id().to_owned()),
                ("G", edge_hunk.id().to_owned()),
                ("space", newline.to_owned()),
            ]
            .into_iter()
            .chain(
                [
                    ("f", "function"),
                    ("t", "class"),
                    ("a", "parameter"),
                    ("c", "comment"),
                    ("e", "entry"),
                    ("T", "test"),
                    ("p", "paragraph"),
                    ("x", "xml-element"),
                ]
                .map(|(key, object)| (key, format!("goto-{direction}-{object}"))),
            );
            assert_eq!(hints.len(), 13, "{mode} {prefix}");
            for (key, command) in commands {
                assert!(
                    matches!(
                        keymap.resolve(&scopes, mode, &[prefix.into(), key.into()]),
                        KeyResolution::Command(actual) if actual == command
                    ),
                    "{mode} {prefix}{key}"
                );
                let label = &catalog.commands.resolve(&command).unwrap().description;
                assert!(
                    hints
                        .iter()
                        .any(|(hint_key, hint)| hint_key == key && hint == label)
                );
            }
        }
    }
}

#[test]
fn the_git_sidebar_and_diff_editor_use_the_global_window_keys() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let keymap = session.binding_catalog().bind_keymap(&session.identities);
    let diff = ["global", "text", "git-diff-editor", "git-diff-layout"];
    for mode in ["normal", "select"] {
        for scopes in [["global", "data", "git-sidebar", "git-diff-layout"], diff] {
            for (key, command) in [
                ("g", "git.sidebar"),
                ("s", "git.diff.layout.split"),
                ("v", "git.diff.layout.toggle"),
            ] {
                assert!(matches!(
                    keymap.resolve(&scopes, mode, &["space".into(), "g".into(), key.into()]),
                    KeyResolution::Command(actual) if actual == command
                ));
            }
            for (key, command) in [
                ("h", "focus-left"),
                ("l", "focus-right"),
                ("q", "pane-close"),
                ("o", "pane-only"),
                ("u", "stack.undo"),
                ("U", "stack.redo"),
                ("z", "pane-zoom"),
                ("H", "swap-left"),
                ("J", "swap-down"),
                ("K", "swap-up"),
                ("L", "swap-right"),
                ("=", "pane-equalize"),
                ("<", "resize-narrower"),
                (">", "resize-wider"),
                ("-", "resize-shorter"),
                ("+", "resize-taller"),
            ] {
                for suffix in [key.to_owned(), format!("C-{key}")] {
                    assert!(matches!(
                        keymap.resolve(&scopes, mode, &["C-w".into(), suffix]),
                        KeyResolution::Command(actual) if actual == command
                    ));
                }
            }
        }
        for key in ["Tab", "v", "w"] {
            assert!(matches!(
                keymap.resolve(&diff, mode, &["space".into(), key.into()]),
                KeyResolution::Unbound
            ));
        }
    }
}

#[test]
fn diff_previews_inherit_text_selection() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let keymap = session.binding_catalog().bind_keymap(&session.identities);
    for scopes in [
        &["global", "text", "preview", "git-diff", "diff-text"][..],
        &["global", "text", "preview", "diff", "git-diff"],
        &["global", "text", "git-diff-editor"],
        &["global", "text", "git-diff-editor", "git-project-diff"],
    ] {
        for mode in ["normal", "select"] {
            for (key, command) in [("a", "append"), ("v", "select-mode")] {
                assert!(matches!(
                    keymap.resolve(scopes, mode, &[key.into()]),
                    KeyResolution::Command(resolved) if resolved == command
                ));
            }
            assert!(matches!(
                keymap.resolve(scopes, mode, &["space".into(), "t".into()]),
                KeyResolution::Unbound
            ));
        }
    }
}

#[test]
fn git_diff_escape_uses_the_focused_editing_mode() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let keymap = session.binding_catalog().bind_keymap(&session.identities);
    let escape = ["Esc".into()];
    for scopes in [
        ["global", "text", "git-diff-editor"],
        ["global", "text", "diff-text"],
        ["global", "text", "git-commit-preview"],
    ] {
        for mode in ["normal", "select", "insert"] {
            assert!(matches!(
                keymap.resolve(&scopes, mode, &escape),
                KeyResolution::Command("escape")
            ));
        }
    }
    for scope in ["git-diff", "git-commit-preview"] {
        assert!(matches!(
            keymap.resolve(&["global", "preview", "diff", scope], "normal", &escape),
            KeyResolution::Command("diff.cancel-range-selection")
        ));
    }
}

#[test]
fn plugin_keys_are_grouped_before_shared_and_global_keys() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "note").unwrap();
    let mut session = fixture.session(&[]);
    session.resize(120, 100);
    session.command("files").unwrap();
    session.input("?");
    let id = session.client_state.focus;
    let view = view_snapshot(&mut session, id);
    let rows = item_rows(&view.content);
    let headings = rows
        .iter()
        .filter(|row| row.id.is_empty())
        .map(|row| (row.text.as_str(), row.style.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        headings,
        [
            ("Files", "status"),
            ("Items", "status"),
            ("List filtering", "status"),
            ("Global", "status")
        ]
    );
    insta::assert_json_snapshot!(
        "default_key_groups",
        rows.iter()
            .map(|row| (&row.id, &row.text))
            .collect::<Vec<_>>()
    );
    session.input("%");
    let view = &session.client_state.views[&session.client_state.focus];
    assert_ne!(
        view.location.selection.selected,
        [] as [std::string::String; 0]
    );
    assert!(
        view.location
            .selection
            .selected
            .iter()
            .all(|id| !id.is_empty())
    );
    assert_eq!(
        view.location.selection.selected.len(),
        view.location
            .display
            .rows
            .iter()
            .filter(|row| !row.id.is_empty())
            .count()
    );
    session.input("g");
    session.input("g");
    assert_ne!(
        session.client_state.views[&session.client_state.focus]
            .location
            .selection
            .primary
            .as_deref(),
        Some("")
    );
}

#[test]
fn pinned_groups_follow_reloaded_labels_and_effective_bindings() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "note").unwrap();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        r#"register-key-scope "files" "Project files"
configure
  keys files normal
    "r" #f
    "z" "files.rename"
"#,
    )
    .unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    session.resize(120, 100);
    session.command("files").unwrap();
    session.input("?");
    let id = session.client_state.focus;
    let view = view_snapshot(&mut session, id);
    let rows = item_rows(&view.content);
    assert_eq!(rows[0].text, "Project files");
    assert_eq!(
        rows.iter().find(|row| row.id == "z").unwrap().text,
        "z                    Rename selection"
    );
    assert!(!rows.iter().any(|row| row.id == "r"));
    session.input("p");
    assert!(session.client_state.help.is_none());
    let pinned = session.client_state.focus;
    fs::write(
        &config,
        r#"register-key-scope "files" "Workspace files"
configure
  keys files normal
    "r" #f
    "b" "files.rename"
    ("C-y" ("n" "C-n")) #f
"#,
    )
    .unwrap();
    session.command("config-reload").unwrap();
    assert_eq!(session.generation, 2, "{}", session.client_state.status);
    assert_eq!(session.client_state.focus, pinned);
    let view = view_snapshot(&mut session, pinned);
    let rows = item_rows(&view.content);
    assert_eq!(rows[0].text, "Workspace files");
    assert_eq!(
        rows.iter()
            .filter(|row| row.text == "Workspace files")
            .count(),
        1
    );
    assert_eq!(
        rows.iter().find(|row| row.id == "b").unwrap().text,
        "b                    Rename selection"
    );
    assert!(!rows.iter().any(|row| ["r", "z"].contains(&row.id.as_str())));
    assert_eq!(
        rows.iter().find(|row| row.id == "y n").unwrap().text,
        "y n                  Yank file names"
    );
}

#[test]
fn unregistered_scope_uses_its_id_as_the_group_label() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        r#"require "zess/ui"
register-command "custom-scope" 'workspace
  lambda : argument
    configure-view : obj 'key-scope "project/custom"
configure
  keys project/custom (normal select)
    "z" "files.rename"
"#,
    )
    .unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    session.resize(120, 100);
    session.command("files").unwrap();
    session.command("custom-scope").unwrap();
    session.input("?");
    let id = session.client_state.focus;
    let view = view_snapshot(&mut session, id);
    let rows = item_rows(&view.content);
    assert_eq!(
        rows.iter()
            .filter(|row| row.id.is_empty())
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>(),
        [
            "project/custom",
            "Files",
            "Items",
            "List filtering",
            "Global"
        ]
    );
    assert_eq!(rows[1].id, "z");
    assert_eq!(rows[1].text, "z                    Rename selection");
}

#[test]
fn enter_opens_help_from_a_prefix_or_fuzzy_match() {
    let fixture = Fixture::new();
    for input in ["hel", "hlp"] {
        let mut session = fixture.session(&[]);
        session.input(":");
        for key in input.chars() {
            session.input(&key.to_string());
        }
        session.input("Enter");
        assert!(session.client_state.help.is_some());
    }
}

#[test]
fn programmatic_command_execution_requires_an_exact_command_name() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);

    for input in ["set-languag", "hlp"] {
        let error = session
            .command(input)
            .expect_err("programmatic execution resolves only exact commands");
        assert_eq!(error.to_string(), format!("unknown command: {input}"));
    }
}

#[test]
fn tab_completes_the_first_match_then_cycles_through_matches() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.resize(80, 24);
    session.input(":");
    let candidates = session.command_candidates("");
    assert!(candidates.len() > 1);
    session.input("Tab");
    assert_eq!(
        session.client_state.prompt.as_ref().unwrap().text,
        candidates[0].name
    );
    session.input("Tab");
    assert_eq!(
        session.client_state.prompt.as_ref().unwrap().text,
        candidates[1].name
    );
    session.input("S-Tab");
    assert_eq!(
        session.client_state.prompt.as_ref().unwrap().text,
        candidates[0].name
    );
    session.input("Esc");
    session.input(":");
    session.input("S-Tab");
    assert_eq!(
        session.client_state.prompt.as_ref().unwrap().text,
        candidates.last().unwrap().name
    );
}

#[test]
fn empty_and_unmatched_commands_do_not_execute_a_candidate() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.input(":");
    session.input("Enter");
    assert!(session.client_state.help.is_none());
    session.input(":");
    for key in "zzzzzzzz".chars() {
        session.input(&key.to_string());
    }
    session.input("Enter");
    assert_eq!(
        session.client_state.status.to_string(),
        "unknown command: zzzzzzzz"
    );
    assert!(session.client_state.help.is_none());
}

#[test]
fn exact_command_takes_priority_over_an_alias_prefix() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        "configure\n  aliases\n    \"helpful\" \"set-language\"\n",
    )
    .unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    session.input(":");
    for key in "help".chars() {
        session.input(&key.to_string());
    }
    assert_eq!(session.command_candidates("help")[0].name, "help");
    session.input("Enter");
    assert!(session.client_state.help.is_some());
}

#[test]
fn command_arguments_are_submitted_without_completion() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.input(":");
    for key in "lang unknown-language".chars() {
        session.input(&key.to_string());
    }
    session.input("Enter");
    assert_eq!(
        session.client_state.status.to_string(),
        "unknown language \"unknown-language\""
    );
}

#[test]
fn script_commands_receive_the_bound_argument_through_an_alias() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r#"register-command "echo-arguments" 'workspace "Echo arguments" (lambda (argument) argument)
configure
  aliases
    "echo" "echo-arguments"
  keys text normal
    "F5" (list "echo" "two words")
    "F6" "echo"
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    session.input("F5");
    assert_eq!(
        session.client_state.status.to_string(),
        r#"{"argument":"two words"}"#
    );
    session.input("F6");
    assert_eq!(session.client_state.status.to_string(), "{}");

    session.command("echo two words").unwrap();
    assert_eq!(
        session.client_state.status.to_string(),
        r#"{"argument":"two words"}"#
    );
    session.command("echo").unwrap();
    assert_eq!(
        session.client_state.status.to_string(),
        r#"{"argument":""}"#
    );
}

#[test]
fn matching_aliases_complete_the_canonical_command() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r#"configure
  aliases
    "语言" "set-language"
    "dialect" "set-language"
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    session.input(":");
    session.input("语");
    assert_eq!(session.command_candidates("语").len(), 1);
    session.input("Tab");
    assert_eq!(
        session.client_state.prompt.as_ref().unwrap().text,
        "set-language"
    );
}

#[test]
fn command_line_entries_exclude_internal_actions() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let candidates = session.command_candidates("");
    for name in [
        "data.move-down",
        "help.close",
        "preview.focus",
        "diff.select-hunk",
        "prompt.submit",
        "move-right",
        "data.count-1",
        "command-prompt",
        "key-sequence-cancel",
        "browser.open-source",
    ] {
        assert!(
            !candidates.iter().any(|candidate| candidate.name == name),
            "{name}"
        );
        let error = session.command(name).unwrap_err();
        assert_eq!(error.to_string(), format!("unknown command: {name}"));
    }
    for name in ["set-language", "restart-client", "restart-session"] {
        assert!(
            candidates.iter().any(|candidate| candidate.name == name),
            "{name}"
        );
    }
    session
        .execute_command("command-prompt", &json!({}))
        .unwrap();
    assert!(matches!(
        session.client_state.prompt.as_ref().unwrap().kind,
        PromptKind::Command
    ));
    session.input("Esc");
    session.input(":");
    assert!(matches!(
        session.client_state.prompt.as_ref().unwrap().kind,
        PromptKind::Command
    ));
}

#[test]
fn command_line_names_complete_independently_of_action_ids() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let scripts = session.scripts.as_mut().unwrap();
    scripts.register_native_action(
        "custom.save",
        "Save a custom buffer",
        zess_plugin::CommandScope::Workspace,
    );
    scripts.register_command_line("custom.save", "save-custom");
    scripts.register_command_alias("save-alias", "save-custom");
    let candidates = session.command_candidates("save-alias");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].name, "save-custom");
    assert_eq!(session.command_candidates("save-custom").len(), 1);
    assert!(
        !session
            .command_candidates("")
            .iter()
            .any(|candidate| candidate.name == "custom.save")
    );
    session.input(":");
    for key in "save-alias".chars() {
        session.input(&key.to_string());
    }
    session.input("Tab");
    assert_eq!(
        session.client_state.prompt.as_ref().unwrap().text,
        "save-custom"
    );
}

#[test]
fn opening_a_draft_from_help_keeps_it_attached_to_the_original_source() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let source = session.client_state.focus;
    session.command("help").unwrap();
    let help = session.client_state.focus;
    session
        .request(
            help,
            HostRequest::Layer {
                purpose: "draft".into(),
                text: "draft text".into(),
                inline: true,
            },
        )
        .unwrap();
    let draft = session.client_state.focus;
    assert!(session.client_state.help.is_none());
    assert!(!session.client_state.views.contains_key(&help));
    assert_eq!(session.client_state.views.parent(draft), Some(source));
    assert_eq!(session.client_state.views.child(source), Some(draft));
    assert_eq!(session.client_state.focus, draft);
    session.command("write").unwrap();
    assert_eq!(session.client_state.focus, source);
    assert_eq!(session.client_state.views.child(source), None);
    assert_eq!(
        session.client_state.views[&source].location.memories["draft:draft"]["text"],
        "draft text"
    );
}
