use super::*;

fn nested_files(fixture: &Fixture) {
    fs::create_dir_all(fixture.0.join("deep/closed/leaf")).unwrap();
    fs::write(fixture.0.join("deep/closed/leaf/first.txt"), "first\n").unwrap();
    fs::write(fixture.0.join("deep/closed/leaf/second.txt"), "second\n").unwrap();
    fs::write(fixture.0.join("root.txt"), "root\n").unwrap();
}

fn type_text(session: &mut Session, text: &str) {
    for character in text.chars() {
        session.input(&character.to_string());
    }
}

#[test]
fn files_lists_names_naturally_and_recursive_find_orders_full_paths() {
    let fixture = Fixture::new();
    for directory in ["Zfolder2", "zfolder10"] {
        fs::create_dir(fixture.0.join(directory)).unwrap();
    }
    for path in [
        "Zfolder2/file10.txt",
        "zfolder10/file2.txt",
        ".env10",
        ".env2",
        "apple02.txt",
        "Apple2.txt",
        "apple10.txt",
        "Banana.txt",
        "chapter２.txt",
        "chapter10.txt",
    ] {
        fs::write(fixture.0.join(path), path).unwrap();
    }
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let view = session.client_state.focus;
    assert_eq!(
        session.client_state.views[&view].item_ids(),
        [
            "Zfolder2",
            "zfolder10",
            ".env2",
            ".env10",
            "Apple2.txt",
            "apple02.txt",
            "apple10.txt",
            "Banana.txt",
            "chapter２.txt",
            "chapter10.txt",
        ]
    );

    session.input("f");
    session.input("A-r");
    type_text(&mut session, ".*");
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&view].item_ids(),
        [
            ".env2",
            ".env10",
            "Apple2.txt",
            "apple02.txt",
            "apple10.txt",
            "Banana.txt",
            "chapter２.txt",
            "chapter10.txt",
            "Zfolder2/file10.txt",
            "zfolder10/file2.txt",
        ]
    );
}

#[test]
fn recursive_queries_match_file_paths_and_open_the_selected_match() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    for (kind_key, query) in [
        (None, "leaf/first.txt"),
        (Some("A-g"), "**/first.?xt"),
        (Some("A-r"), r"^deep/.*/first\.txt$"),
        (Some("A-r"), r"leaf/first\.txt"),
    ] {
        let mut session = fixture.session(&[]);
        session.command("files").unwrap();
        settle(&mut session);
        session.input("f");
        if let Some(key) = kind_key {
            session.input(key);
        }
        type_text(&mut session, query);
        settle(&mut session);
        assert!(
            session
                .client_state
                .prompt
                .as_ref()
                .unwrap()
                .error
                .is_none(),
            "{query}"
        );
        assert_eq!(
            session.client_state.views[&session.client_state.focus].item_ids(),
            ["deep/closed/leaf/first.txt"],
            "{query}"
        );
        session.input("Enter");
        settle(&mut session);
        let buffer = session.client_state.views[&session.client_state.focus]
            .location
            .buffer;
        let Buffer::Text(text) = &session.buffers[&buffer] else {
            panic!("matching file was not opened: {query}");
        };
        assert_eq!(text.text(), "first\n", "{query}");
    }
}

#[test]
fn literal_queries_match_names_containing_query_kind_prefixes() {
    let fixture = Fixture::new();
    for name in ["re:notes.txt", "glob:notes.txt", "notes.txt"] {
        fs::write(fixture.0.join(name), name).unwrap();
    }
    for entry in ["/", "f"] {
        for query in ["re:", "glob:"] {
            let mut session = fixture.session(&[]);
            session.command("files").unwrap();
            settle(&mut session);
            session.input(entry);
            type_text(&mut session, query);
            settle(&mut session);
            assert!(matches!(
                session.client_state.prompt.as_ref().unwrap().query(),
                Some((zess_filter::QueryKind::Plain, text)) if text == query
            ));
            assert_eq!(
                session.client_state.views[&session.client_state.focus].item_ids(),
                [format!("{query}notes.txt")]
            );
        }
    }
}

#[test]
fn invalid_recursive_queries_preserve_results_and_selection_until_corrected() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("f");
    session.input("A-r");
    type_text(&mut session, ".");
    settle(&mut session);
    session.input("Down");
    let view = &session.client_state.views[&session.client_state.focus];
    let expected = view.item_ids();
    let selection = serde_json::to_value(&view.location.selection).unwrap();
    session.input("[");
    session.tick();
    let view = &session.client_state.views[&session.client_state.focus];
    assert_eq!(view.item_ids(), expected);
    assert_eq!(
        serde_json::to_value(&view.location.selection).unwrap(),
        selection
    );
    assert!(
        session
            .client_state
            .prompt
            .as_ref()
            .unwrap()
            .error
            .is_some()
    );
    session.input("Backspace");
    assert!(
        session
            .client_state
            .prompt
            .as_ref()
            .unwrap()
            .error
            .is_none()
    );
    assert_eq!(
        session.client_state.views[&session.client_state.focus].item_ids(),
        expected
    );
}

#[test]
fn query_kind_shortcuts_toggle_matching_and_allow_keymap_overrides() {
    let scripts = Fixture::new();
    let fixture = Fixture::new();
    fs::write(fixture.0.join("one.rs"), "one").unwrap();
    fs::write(fixture.0.join("two.txt"), "two").unwrap();
    let config = scripts.write(
        "query-shortcut.w",
        "require \"zess/config\"\nconfigure\n  keys global prompt\n    \"A-g\" \"prompt.clear\"\n",
    );
    for entry in ["/", "f"] {
        let mut session = fixture.session(&[]);
        session.command("files").unwrap();
        settle(&mut session);
        session.input(entry);
        type_text(&mut session, "*.rs");
        settle(&mut session);
        assert_eq!(
            session.client_state.views[&session.client_state.focus].item_ids(),
            [] as [std::string::String; 0]
        );
        session.input("Left");
        let cursor = session.client_state.prompt.as_ref().unwrap().cursor;
        session.input("A-g");
        assert_eq!(session.client_state.prompt.as_ref().unwrap().text, "*.rs");
        assert_eq!(session.client_state.prompt.as_ref().unwrap().cursor, cursor);
        assert_eq!(
            prompt_text(&mut session),
            format!(
                "{}(glob):*.rs",
                if entry == "/" { "filter" } else { "find" }
            )
        );
        assert_eq!(
            session.client_state.views[&session.client_state.focus].item_ids(),
            ["one.rs"]
        );
        assert!(matches!(
            session.client_state.prompt.as_ref().unwrap().query(),
            Some((zess_filter::QueryKind::Glob, "*.rs"))
        ));
        session.input("A-g");
        assert_eq!(
            session.client_state.views[&session.client_state.focus].item_ids(),
            [] as [std::string::String; 0]
        );
        session.input("A-r");
        assert_eq!(session.client_state.prompt.as_ref().unwrap().cursor, cursor);
        assert_eq!(
            prompt_text(&mut session),
            format!("{}(re):*.rs", if entry == "/" { "filter" } else { "find" })
        );
        assert!(
            session
                .client_state
                .prompt
                .as_ref()
                .unwrap()
                .error
                .is_some()
        );
        session.input("A-r");
        assert!(matches!(
            session.client_state.prompt.as_ref().unwrap().query(),
            Some((zess_filter::QueryKind::Plain, "*.rs"))
        ));

        let mut overridden = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
        overridden.command("files").unwrap();
        settle(&mut overridden);
        overridden.input(entry);
        type_text(&mut overridden, "*.rs");
        settle(&mut overridden);
        assert_eq!(
            overridden.client_state.prompt.as_ref().unwrap().text,
            "*.rs"
        );
        overridden.input("A-g");
        let prompt = overridden.client_state.prompt.as_ref().unwrap();
        assert_eq!(prompt.text, "");
        assert!(prompt.error.is_none());
    }
}

#[test]
fn query_editing_keeps_the_matching_kind_when_moving_or_clearing_input() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("one.rs"), "one").unwrap();
    for entry in ["/", "f"] {
        let mut session = fixture.session(&[]);
        session.command("files").unwrap();
        settle(&mut session);
        session.input(entry);
        session.input("A-r");
        type_text(&mut session, "école");
        for key in ["Home", "Left", "Backspace"] {
            session.input(key);
        }
        assert_eq!(session.client_state.prompt.as_ref().unwrap().text, "école");
        for key in ["X", "Delete"] {
            session.input(key);
        }
        assert_eq!(session.client_state.prompt.as_ref().unwrap().text, "Xcole");
        for key in ["End", "Backspace"] {
            session.input(key);
        }
        assert_eq!(session.client_state.prompt.as_ref().unwrap().text, "Xcol");
        session.input("C-u");
        assert_eq!(session.client_state.prompt.as_ref().unwrap().text, "");
        assert!(matches!(
            session.client_state.prompt.as_ref().unwrap().query(),
            Some((zess_filter::QueryKind::Regex, ""))
        ));
        assert!(
            session
                .client_state
                .prompt
                .as_ref()
                .unwrap()
                .error
                .is_none()
        );
    }
}

#[test]
fn create_and_rename_input_preserves_the_source_selection() {
    let scripts = Fixture::new();
    let fixture = Fixture::new();
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(fixture.0.join(name), name).unwrap();
    }
    let config = scripts.write(
        "file-input-key.w",
        "configure\n  keys files insert\n    \"x\" \"data.move-down\"\n  keys files prompt\n    \"y\" \"data.move-down\"\n",
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    session.command("files").unwrap();
    settle(&mut session);
    session.input("j");
    settle(&mut session);
    let source = session.client_state.focus;
    let selected = selected_row(&session, source).id.clone();
    for command in ["files.create", "files.rename"] {
        session.command(command).unwrap();
        session.input("C-u");
        for key in [
            "Down", "Up", "Tab", "S-Tab", "C-n", "C-p", "x", "y", "j", "k",
        ] {
            session.input(key);
            assert_eq!(
                selected_row(&session, source).id,
                selected,
                "{command}: {key}"
            );
        }
        assert_eq!(
            prompt_text(&mut session),
            format!(
                "{}: xyjk",
                if command == "files.create" {
                    "create"
                } else {
                    "rename"
                }
            )
        );
        session.input("Esc");
        assert!(session.client_state.prompt.is_none());
        assert_eq!(selected_row(&session, source).id, selected);
        assert!(!session.modified());
    }
}

#[test]
fn minibuffer_input_preserves_the_text_and_its_mode() {
    let scripts = Fixture::new();
    let fixture = Fixture::new();
    let path = fixture.0.join("source.txt");
    fs::write(&path, "source\n").unwrap();
    let config = scripts.write(
        "text-prompt.w",
        r#"require "zess/ui"
register-command "ask" 'workspace "Ask for input"
  lambda : argument
    request-mini-buffer "answer" ""
configure
  keys text insert
    "x" "insert-newline"
  keys text prompt
    "y" "insert-newline"
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[path], Some(config)).unwrap();
    session.input("i");
    session.command("ask").unwrap();
    for key in ["x", "y", "Down", "Up", "Left", "Backspace", "z"] {
        session.input(key);
    }
    assert_eq!(prompt_text(&mut session), "answer: zy");
    session.input("Esc");
    assert!(session.client_state.prompt.is_none());
    let Buffer::Text(text) = &session.buffers[&session.client_state.views
        [&session.client_state.focus]
        .location
        .buffer]
    else {
        panic!("source is no longer a text buffer");
    };
    assert_eq!(text.text(), "source\n");
    assert_eq!(text.view(session.client_state.focus).mode(), "insert");
}

#[test]
fn find_opens_the_selected_file_and_restores_the_editor() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    let original_path = fixture.0.join("root.txt");
    let mut session = fixture.session(std::slice::from_ref(&original_path));
    let editor = session.client_state.focus;
    let original_buffer = session.client_state.views[&editor].location.buffer;
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    assert!(
        !session.client_state.views[&source]
            .item_ids()
            .contains(&"deep/closed/leaf/first.txt".into())
    );
    session.input("f");
    type_text(&mut session, "closed/leaf/");
    settle(&mut session);
    assert_eq!(
        &*session
            .identities
            .mode_name(session.client_state.views[&source].location.mode),
        "find"
    );
    assert_eq!(
        session.client_state.views[&source].item_ids(),
        ["deep/closed/leaf/first.txt", "deep/closed/leaf/second.txt"]
    );
    session.input("Tab");
    assert_eq!(
        selected_row(&session, source).id,
        "deep/closed/leaf/second.txt"
    );
    session.input("S-Tab");
    assert_eq!(
        selected_row(&session, source).id,
        "deep/closed/leaf/first.txt"
    );
    session.input("Tab");
    session.input("Enter");
    settle(&mut session);
    assert!(session.client_state.prompt.is_none());
    assert_eq!(session.client_state.focus, editor);
    assert!(session.preview_target(editor).is_none());
    let Buffer::Text(text) = &session.buffers[&session.client_state.views[&editor].location.buffer]
    else {
        panic!("selected file was not opened");
    };
    assert_eq!(
        text.path(),
        Some(fixture.0.join("deep/closed/leaf/second.txt").as_path())
    );
    assert_eq!(text.text(), "second\n");
    let Buffer::Text(original) = &session.buffers[&original_buffer] else {
        panic!("original buffer was lost");
    };
    assert_eq!(original.path(), Some(original_path.as_path()));
    assert_eq!(original.text(), "root\n");
}

#[test]
fn a_completed_find_with_no_matches_clears_the_previous_preview() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "original preview\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    assert_eq!(preview_text(&session, source), "original preview\n");

    session.input("f");
    assert!(session.client_state.views[&source].location.display.loading);
    assert_eq!(preview_text(&session, source), "original preview\n");

    type_text(&mut session, "missing");
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&source].item_ids(),
        [] as [std::string::String; 0]
    );
    assert!(matches!(
        preview_surface_snapshot(&mut session, source).content,
        ViewContent::Items { rows } if rows.is_empty()
    ));
}

#[test]
fn empty_search_keeps_the_prompt_open() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("f");
    type_text(&mut session, "missing");
    settle(&mut session);
    session.input("Enter");
    assert!(session.client_state.prompt.is_some());
    assert_eq!(session.client_state.focus, source);
    assert_eq!(
        session.client_state.views[&source].item_ids(),
        [] as [std::string::String; 0]
    );
    session.input("Esc");
    assert!(session.client_state.prompt.is_none());
    assert_eq!(
        &*session
            .identities
            .mode_name(session.client_state.views[&source].location.mode),
        "normal"
    );
}

#[test]
fn failed_open_keeps_search_available() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("f");
    type_text(&mut session, "first.txt");
    settle(&mut session);
    fs::remove_file(fixture.0.join("deep/closed/leaf/first.txt")).unwrap();
    fs::create_dir(fixture.0.join("deep/closed/leaf/first.txt")).unwrap();
    session.input("Enter");
    assert!(session.client_state.prompt.is_some());
    assert_eq!(session.client_state.focus, source);
    assert_eq!(
        session.client_state.views[&source].item_ids(),
        ["deep/closed/leaf/first.txt"]
    );
    session.input("Esc");
    assert!(session.client_state.prompt.is_none());
    assert_eq!(
        &*session
            .identities
            .mode_name(session.client_state.views[&source].location.mode),
        "normal"
    );
}

#[test]
fn incoming_search_results_preserve_the_selected_file() {
    let fixture = Fixture::new();
    for index in 0..20 {
        let directory = fixture.0.join(format!("directory-{index:02}"));
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("file.txt"), "content\n").unwrap();
    }
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("f");
    wait_until(&mut session, |session| {
        session.client_state.views[&source]
            .location
            .display
            .rows
            .len()
            >= 2
            && session.client_state.views[&source].location.display.loading
    });
    session.input("Down");
    let selected = selected_row(&session, source).id.clone();
    let count = session.client_state.views[&source]
        .location
        .display
        .rows
        .len();
    settle(&mut session);
    assert!(
        session.client_state.views[&source]
            .location
            .display
            .rows
            .len()
            > count
    );
    assert_eq!(selected_row(&session, source).id, selected);
}

#[test]
fn escape_restores_the_tree_and_selection() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("j");
    settle(&mut session);
    let source = session.client_state.focus;
    let original = session.client_state.views[&source]
        .location
        .selection
        .clone();
    let rows = session.client_state.views[&source].item_ids();
    session.input("f");
    type_text(&mut session, "first");
    session.input("Esc");
    let stats = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    );
    assert!(
        stats["jobs"].as_u64().unwrap() <= 1,
        "only the restored preview may still be loading: {stats}"
    );
    settle(&mut session);
    assert!(session.client_state.prompt.is_none());
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .primary,
        original.primary
    );
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .selected,
        original.selected
    );
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .anchor,
        original.anchor
    );
    assert_eq!(session.client_state.views[&source].item_ids(), rows);
    session.input("f");
    type_text(&mut session, "second");
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&source].item_ids(),
        ["deep/closed/leaf/second.txt"]
    );
    session.input("Esc");
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .primary,
        original.primary
    );
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .selected,
        original.selected
    );
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .anchor,
        original.anchor
    );
    assert_eq!(session.client_state.views[&source].item_ids(), rows);
}

#[test]
fn recursive_search_respects_the_ignored_paths_setting() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    fs::create_dir_all(fixture.0.join("ignored/deeper")).unwrap();
    fs::write(fixture.0.join("ignored/deeper/secret.txt"), "secret\n").unwrap();
    fs::write(fixture.0.join("deep/closed/leaf/hidden.txt"), "hidden\n").unwrap();
    fs::write(fixture.0.join(".gitignore"), "ignored/\nhidden.txt\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("f");
    settle(&mut session);
    let paths = session.client_state.views[&source].item_ids();
    assert!(paths.contains(&"deep/closed/leaf/first.txt".into()));
    assert!(!paths.contains(&"ignored/deeper/secret.txt".into()));
    assert!(!paths.contains(&"deep/closed/leaf/hidden.txt".into()));
    session.input("Esc");
    session.command("files.toggle_ignored").unwrap();
    session.input("f");
    type_text(&mut session, "secret");
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&source].item_ids(),
        ["ignored/deeper/secret.txt"]
    );
    session.input("Enter");
    settle(&mut session);
    let Buffer::Text(text) = &session.buffers[&session.client_state.views
        [&session.client_state.focus]
        .location
        .buffer]
    else {
        panic!("selected file was not opened");
    };
    assert_eq!(
        text.path(),
        Some(fixture.0.join("ignored/deeper/secret.txt").as_path())
    );
}

#[test]
fn find_uses_configured_bindings_and_appears_in_help() {
    let scripts = Fixture::new();
    let fixture = Fixture::new();
    nested_files(&fixture);
    let config = scripts.write(
        "custom-key.w",
        "configure\n  keys files (normal select)\n    \"F\" \"files.find\"\n  keys files.find prompt\n    \"C-j\" \"data.move-down\"\n",
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    session.command("files").unwrap();
    settle(&mut session);
    session.input("?");
    let help = session.client_state.help.as_ref().unwrap().view;
    assert!(
        session.client_state.views[&help]
            .location
            .display
            .rows
            .iter()
            .find(|row| row.id.split(", ").any(|key| key == "F"))
            .unwrap()
            .text
            .ends_with("Find files recursively")
    );
    session.input("q");
    session.input("F");
    type_text(&mut session, "leaf/");
    settle(&mut session);
    session.input("C-j");
    assert_eq!(
        selected_row(&session, session.client_state.focus).id,
        "deep/closed/leaf/second.txt"
    );
}

#[test]
fn tree_motions_do_not_cross_hidden_parent_directories_after_filtering() {
    let fixture = Fixture::new();
    for dir in ["a", "b"] {
        fs::create_dir(fixture.0.join(dir)).unwrap();
        fs::write(fixture.0.join(dir).join("match"), "content\n").unwrap();
    }
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let view = session.client_state.focus;
    session.input("l");
    settle(&mut session);
    session.input("A-n");
    assert_eq!(selected_row(&session, view).id, "b");
    session.input("l");
    settle(&mut session);
    session.input("A-i");
    assert_eq!(selected_row(&session, view).id, "b/match");

    session.input("/");
    type_text(&mut session, "match");
    session.input("Enter");
    assert_eq!(
        session.client_state.views[&view].item_ids(),
        ["a/match", "b/match"]
    );
    session.input("A-p");
    assert_eq!(selected_row(&session, view).id, "b/match");
}

#[test]
fn filtering_shows_the_query_once_and_cancel_restores_the_applied_filter() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("needle.txt"), "content\n").unwrap();
    let status = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&fixture.0)
        .status()
        .unwrap();
    assert!(status.success());
    for (kind, matching_id) in [("files", "needle.txt"), ("git-sidebar", "file:needle.txt")] {
        let mut session = fixture.session(&[]);
        session
            .open_plugin(session.client_state.focus, kind, json!({}))
            .unwrap();
        settle(&mut session);
        let source = session.client_state.focus;
        session.input("/");
        type_text(&mut session, "needle");
        assert_eq!(prompt_text(&mut session), "filter:needle");
        let before = view_snapshot(&mut session, source);
        assert_eq!(before.header, "");
        session.input("Enter");
        let filtered = view_snapshot(&mut session, source);
        assert_eq!(filtered.header.trim(), "/needle");
        assert_eq!(
            session.client_state.views[&source].item_ids(),
            [matching_id]
        );
        session.input("/");
        type_text(&mut session, "missing");
        session.input("Esc");
        let updated = view_snapshot(&mut session, source);
        assert_eq!(updated.header, filtered.header);
        assert_eq!(
            session.client_state.views[&source].item_ids(),
            [matching_id]
        );
    }
}

#[test]
fn closing_help_restores_find_input_and_its_original_cancellation_target() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("j");
    let source = session.client_state.focus;
    let original =
        serde_json::to_value(&session.client_state.views[&source].location.selection).unwrap();
    let rows = session.client_state.views[&source].item_ids();
    session.input("f");
    type_text(&mut session, "first");
    settle(&mut session);
    session.command("help").unwrap();
    session.execute_command("help.close", &json!({})).unwrap();
    assert_eq!(session.client_state.focus, source);
    assert_eq!(session.active_prompt().unwrap().text, "first");
    assert_eq!(
        session.client_state.views[&source].location.mode,
        session.identities.intern_mode("find")
    );
    assert_eq!(
        session.client_state.views[&source].item_ids(),
        ["deep/closed/leaf/first.txt"]
    );
    session.input("C-u");
    type_text(&mut session, "second");
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&source].item_ids(),
        ["deep/closed/leaf/second.txt"]
    );
    session.input("Esc");
    settle(&mut session);
    assert!(session.client_state.prompt.is_none());
    assert_eq!(
        session.client_state.views[&source].location.mode,
        ModeId::NORMAL
    );
    assert_eq!(session.client_state.views[&source].item_ids(), rows);
    assert_eq!(
        serde_json::to_value(&session.client_state.views[&source].location.selection).unwrap(),
        original
    );
}

#[test]
fn pinning_help_cancels_find_before_leaving_the_source_in_another_split() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    let rows = session.client_state.views[&source].item_ids();
    session.input("f");
    type_text(&mut session, "first");
    session.command("help").unwrap();
    session.execute_command("help.pin", &json!({})).unwrap();
    assert!(session.client_state.help.is_none());
    assert!(session.client_state.prompt.is_none());
    assert_eq!(
        session.client_state.views[&source].location.mode,
        ModeId::NORMAL
    );
    session.focus_view(source).unwrap();
    settle(&mut session);
    assert_eq!(session.client_state.views[&source].item_ids(), rows);
    session.input("f");
    assert_eq!(session.active_prompt().unwrap().text, "");
}

#[test]
fn changing_the_source_mode_ends_find_while_help_owns_its_input() {
    let fixture = Fixture::new();
    nested_files(&fixture);
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    let rows = session.client_state.views[&source].item_ids();
    session.input("f");
    type_text(&mut session, "first");
    settle(&mut session);
    session.command("help").unwrap();
    session
        .request(
            source,
            HostRequest::SetMode {
                mode: "normal".into(),
            },
        )
        .unwrap();
    assert!(session.client_state.help.is_some());
    session.execute_command("help.close", &json!({})).unwrap();
    settle(&mut session);
    assert_eq!(session.client_state.focus, source);
    assert!(session.client_state.prompt.is_none());
    assert_eq!(
        session.client_state.views[&source].location.mode,
        ModeId::NORMAL
    );
    assert_eq!(session.client_state.views[&source].item_ids(), rows);
}
