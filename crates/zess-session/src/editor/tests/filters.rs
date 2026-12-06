use super::*;
use zess_filter::QueryKind::{self, Glob, Plain, Regex};

fn query(session: &mut Session, kind: QueryKind, value: &str) {
    let previous = session
        .client_state
        .prompt
        .as_ref()
        .unwrap()
        .query()
        .unwrap()
        .0;
    let prompt = session.client_state.prompt.as_mut().unwrap();
    prompt.text = value.into();
    prompt.cursor = value.len();
    prompt.error = None;
    if previous == kind {
        session.update_prompt().unwrap();
    } else {
        session.input(match kind {
            Glob => "A-g",
            Regex => "A-r",
            Plain => match previous {
                Glob => "A-g",
                Regex => "A-r",
                Plain => unreachable!(),
            },
        });
    }
}

#[test]
fn file_filters_support_globs_and_regexes_without_changing_literal_case() {
    let fixture = Fixture::new();
    for name in ["Alpha.rs", "beta.rs", "école.txt"] {
        fs::write(fixture.0.join(name), name).unwrap();
    }
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("/");
    for (kind, value, expected, prompt) in [
        (Plain, "alpha", vec![], "filter:alpha"),
        (Plain, "Alpha", vec!["Alpha.rs"], "filter:Alpha"),
        (
            Glob,
            "*.rs",
            vec!["Alpha.rs", "beta.rs"],
            "filter(glob):*.rs",
        ),
        (
            Regex,
            "^é.*\\.txt$",
            vec!["école.txt"],
            "filter(re):^é.*\\.txt$",
        ),
    ] {
        query(&mut session, kind, value);
        assert!(
            session
                .client_state
                .prompt
                .as_ref()
                .unwrap()
                .error
                .is_none(),
            "{}",
            session.client_state.status
        );
        assert_eq!(
            session.client_state.views[&session.client_state.focus].item_ids(),
            expected
        );
        assert_eq!(prompt_text(&mut session), prompt);
        assert_eq!(
            session.client_state.views[&session.client_state.focus]
                .location
                .display
                .header,
            ""
        );
    }
}

#[test]
fn rooted_file_filter_reveals_the_path_to_a_collapsed_directory() {
    let fixture = Fixture::new();
    for directory in ["client[ work/src", "client[ work/src2", "server/src"] {
        fs::create_dir_all(fixture.0.join(directory)).unwrap();
        fs::write(fixture.0.join(directory).join("codec.rs"), "text").unwrap();
        fs::write(fixture.0.join(directory).join("notes.txt"), "text").unwrap();
    }
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&session.client_state.focus].item_ids(),
        ["client[ work", "server"]
    );

    session.input("/");
    query(&mut session, Regex, r#""./client[ work/src" \.rs$"#);
    settle(&mut session);
    assert!(
        session
            .client_state
            .prompt
            .as_ref()
            .unwrap()
            .error
            .is_none(),
        "{}",
        session.client_state.status
    );
    assert_eq!(
        session.client_state.views[&session.client_state.focus].item_ids(),
        [
            "client[ work",
            "client[ work/src",
            "client[ work/src/codec.rs"
        ]
    );

    session.input("Esc");
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&session.client_state.focus].item_ids(),
        ["client[ work", "server"]
    );
}

#[test]
fn changing_the_rooted_find_scope_searches_the_new_directory_recursively() {
    let fixture = Fixture::new();
    for directory in ["client/src/deep", "client/src2/deep", "server/src/deep"] {
        fs::create_dir_all(fixture.0.join(directory)).unwrap();
        fs::write(fixture.0.join(directory).join("codec.rs"), "text").unwrap();
        fs::write(fixture.0.join(directory).join("notes.txt"), "text").unwrap();
    }
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("f");
    for (scope, expected) in [
        ("./client/src **/*.rs", "client/src/deep/codec.rs"),
        ("./server/src **/*.rs", "server/src/deep/codec.rs"),
    ] {
        query(&mut session, Glob, scope);
        settle(&mut session);
        assert!(
            session
                .client_state
                .prompt
                .as_ref()
                .unwrap()
                .error
                .is_none(),
            "{}",
            session.client_state.status
        );
        assert_eq!(
            session.client_state.views[&session.client_state.focus].item_ids(),
            [expected]
        );
    }
}

#[test]
fn invalid_filter_submission_keeps_the_last_results_and_view_position_until_corrected() {
    let fixture = Fixture::new();
    for index in 0..30 {
        fs::write(fixture.0.join(format!("file-{index:02}.txt")), "text").unwrap();
    }
    let status = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&fixture.0)
        .status()
        .unwrap();
    assert!(status.success());
    for kind in ["files", "git", "help"] {
        let mut session = fixture.session(&[]);
        session.command("files").unwrap();
        settle(&mut session);
        if kind == "git" {
            session.command("git").unwrap();
            settle(&mut session);
        } else if kind == "help" {
            session.input("?");
            session.input("p");
        }
        session.input("/");
        query(&mut session, Regex, ".");
        session
            .client_state
            .views
            .get_mut(&session.client_state.focus)
            .unwrap()
            .location
            .scroll = 3;
        let location = &mut session
            .client_state
            .views
            .get_mut(&session.client_state.focus)
            .unwrap()
            .location;
        location.scroll_mode = ScrollMode::UserControlled;
        let id = location
            .display
            .rows
            .iter()
            .filter(|row| !row.id.is_empty())
            .nth(4)
            .unwrap()
            .id
            .clone();
        location.selection = ItemSelection {
            primary: Some(id.clone()),
            selected: vec![id.clone()],
            anchor: Some(id),
        };
        let rows = serde_json::to_value(&location.display.rows).unwrap();
        let selection = serde_json::to_value(&location.selection).unwrap();
        for invalid_kind in [Regex, Glob] {
            query(&mut session, invalid_kind, "[");
            assert!(
                session
                    .client_state
                    .prompt
                    .as_ref()
                    .unwrap()
                    .error
                    .is_some(),
                "{kind}"
            );
            session.tick();
            let location = &session.client_state.views[&session.client_state.focus].location;
            assert_eq!(
                serde_json::to_value(&location.display.rows).unwrap(),
                rows,
                "{kind}"
            );
            assert_eq!(
                serde_json::to_value(&location.selection).unwrap(),
                selection,
                "{kind}"
            );
            assert_eq!(location.scroll, 3, "{kind}");
            assert!(location.filter.query().kind == Regex);
            assert_eq!(location.filter.query().text, ".");
            assert!(
                session
                    .client_state
                    .prompt
                    .as_ref()
                    .unwrap()
                    .error
                    .is_some(),
                "{kind}"
            );
            let error = session.snapshot().prompt.unwrap().error.unwrap();
            assert!(!error.contains('\n'));
            assert!(error.contains("unclosed"), "{kind}: {error}");
        }
        session.input("Enter");
        assert!(
            session
                .active_prompt()
                .and_then(|prompt| prompt.error.as_ref())
                .is_some()
        );
        let location = &session.client_state.views[&session.client_state.focus].location;
        assert_eq!(
            serde_json::to_value(&location.display.rows).unwrap(),
            rows,
            "{kind}"
        );
        assert_eq!(location.scroll, 3, "{kind}");

        query(&mut session, Regex, ".*");
        session.input("Enter");
        assert!(session.active_prompt().is_none());
        let location = &session.client_state.views[&session.client_state.focus].location;
        assert_eq!(location.mode, ModeId::NORMAL);
        assert!(location.filter.query().kind == Regex);
        assert_eq!(location.filter.query().text, ".*");
    }
}

#[test]
fn escaping_a_file_filter_restores_the_applied_query_and_position_after_refresh() {
    let fixture = Fixture::new();
    for index in 0..25 {
        fs::write(fixture.0.join(format!("file-{index:02}.txt")), "").unwrap();
    }
    fs::write(fixture.0.join("other.log"), "").unwrap();
    let mut session = fixture.session(&[]);
    session.resize(80, 12);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("/");
    query(&mut session, Glob, "*.txt");
    session.input("Enter");
    let view = session.client_state.focus;
    view_snapshot(&mut session, view);
    session
        .execute_command("data.goto-last", &json!({}))
        .unwrap();
    let before = view_snapshot(&mut session, view);
    assert!(before.scroll > 0);
    let selection = before.selection;
    let first_visible = item_rows(&before.content)[before.scroll].id.clone();

    session.input("/");
    query(&mut session, Plain, "file-00");
    fs::write(fixture.0.join("file-00-added.txt"), "").unwrap();
    wait_until(&mut session, |session| {
        let ids = session.client_state.views[&view].item_ids();
        ids.len() == 2 && ids.iter().any(|id| id == "file-00-added.txt")
    });
    session.input("Esc");
    settle(&mut session);

    let after = view_snapshot(&mut session, view);
    assert!(session.active_prompt().is_none());
    assert_eq!(after.mode, "normal");
    assert_eq!(after.selection, selection);
    assert_eq!(item_rows(&after.content)[after.scroll].id, first_visible);
    let restored = item_rows(&after.content)
        .iter()
        .find(|row| row.id == "file-00-added.txt")
        .unwrap();
    assert_eq!(restored.matches.len(), 1);
    assert_eq!(
        &restored.text[restored.matches[0].clone()],
        "file-00-added.txt"
    );
    let ids = session.client_state.views[&view].item_ids();
    assert!(ids.iter().any(|id| id == "file-00-added.txt"));
    assert!(!ids.iter().any(|id| id == "other.log"));
    session.input("/");
    assert!(matches!(
        session.active_prompt().unwrap().query(),
        Some((Glob, "*.txt"))
    ));
}

#[test]
fn help_filters_keep_case_insensitive_matching_across_refresh_and_split() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    session.input("?");
    session.input("p");
    session.input("/");
    for (kind, value) in [(Plain, "RENAME"), (Glob, "*RENAME*"), (Regex, "RENAME")] {
        query(&mut session, kind, value);
        assert!(
            session
                .client_state
                .prompt
                .as_ref()
                .unwrap()
                .error
                .is_none()
        );
        let rows = &session.client_state.views[&session.client_state.focus]
            .location
            .display
            .rows;
        assert_eq!(rows[0].text, "Files");
        assert_eq!(rows.iter().filter(|row| !row.id.is_empty()).count(), 1);
        assert!(rows.iter().any(|row| row.text.contains("Rename")));
    }
    session.input("Enter");
    session.command("vsplit").unwrap();
    let rows = &session.client_state.views[&session.client_state.focus]
        .location
        .display
        .rows;
    assert_eq!(rows.iter().filter(|row| !row.id.is_empty()).count(), 1);
    session.command("config-reload").unwrap();
    let rows = &session.client_state.views[&session.client_state.focus]
        .location
        .display
        .rows;
    assert_eq!(rows.iter().filter(|row| !row.id.is_empty()).count(), 1);
}

#[test]
fn outline_filters_match_symbol_names_and_preserve_valid_state_after_invalid_input() {
    let fixture = Fixture::new();
    let path = fixture.0.join("example.rs");
    fs::write(&path, "fn Alpha() {}\nfn beta() {}\nfn école() {}\n").unwrap();
    let mut session = fixture.session(&[path]);
    session.command("outline").unwrap();
    session.input("/");
    for (kind, value, expected) in [
        (Plain, "alpha", ""),
        (Glob, "A*", "Alpha"),
        (Regex, "^é", "école"),
    ] {
        query(&mut session, kind, value);
        assert!(
            session
                .client_state
                .prompt
                .as_ref()
                .unwrap()
                .error
                .is_none(),
            "{}",
            session.client_state.status
        );
        let rows = &session.client_state.views[&session.client_state.focus]
            .location
            .display
            .rows;
        assert_eq!(rows.len(), usize::from(!expected.is_empty()));
        if !expected.is_empty() {
            assert!(rows[0].text.ends_with(expected));
        }
        assert_eq!(
            session.client_state.views[&session.client_state.focus]
                .location
                .display
                .header,
            ""
        );
    }
    let before = serde_json::to_value(
        &session.client_state.views[&session.client_state.focus]
            .location
            .display
            .rows,
    )
    .unwrap();
    let selection = serde_json::to_value(
        &session.client_state.views[&session.client_state.focus]
            .location
            .selection,
    )
    .unwrap();
    query(&mut session, Regex, "[");
    assert!(
        session
            .client_state
            .prompt
            .as_ref()
            .unwrap()
            .error
            .is_some()
    );
    session.tick();
    assert_eq!(
        serde_json::to_value(
            &session.client_state.views[&session.client_state.focus]
                .location
                .display
                .rows
        )
        .unwrap(),
        before
    );
    assert_eq!(
        serde_json::to_value(
            &session.client_state.views[&session.client_state.focus]
                .location
                .selection
        )
        .unwrap(),
        selection
    );
    session.input("Enter");
    assert!(
        session
            .active_prompt()
            .and_then(|prompt| prompt.error.as_ref())
            .is_some()
    );
    query(&mut session, Regex, "^é");
    session.input("Enter");
    assert_eq!(
        session.client_state.views[&session.client_state.focus]
            .location
            .display
            .header,
        "/^é"
    );
    session.command("vsplit").unwrap();
    assert_eq!(
        serde_json::to_value(
            &session.client_state.views[&session.client_state.focus]
                .location
                .display
                .rows
        )
        .unwrap(),
        before
    );
}

#[test]
fn configuration_reload_restores_the_outline_filter_and_selection_when_returning_to_it() {
    let fixture = Fixture::new();
    let path = fixture.write(
        "example.rs",
        "fn alpha() {}\nfn bravo() {}\nfn bravura() {}\n",
    );
    let mut session = fixture.session(&[path]);
    session.command("outline").unwrap();
    session.execute_command("data.filter", &json!({})).unwrap();
    session
        .execute_command("prompt.insert-text", &json!({"text":"brav"}))
        .unwrap();
    session
        .execute_command("prompt.submit", &json!({}))
        .unwrap();
    session
        .execute_command("data.move-down", &json!({}))
        .unwrap();
    let view = session.client_state.focus;
    let before = view_snapshot(&mut session, view);
    let rows = item_rows(&before.content);
    assert!(rows[0].text.ends_with("bravo"));
    assert!(rows[1].text.ends_with("bravura"));
    assert!(matches!(
        &before.selection,
        zess_protocol::ViewSelection::Items { primary: Some(id), .. } if id == &rows[1].id
    ));

    session
        .navigate(
            view,
            Navigation::Push {
                kind: "files".into(),
                argument: json!({}),
            },
        )
        .unwrap();
    session.command("config-reload").unwrap();
    session.navigate(view, Navigation::Back).unwrap();

    let restored = view_snapshot(&mut session, view);
    assert_eq!(restored.buffer_id, before.buffer_id);
    assert_eq!(restored.content, before.content);
    assert_eq!(restored.selection, before.selection);
    assert_eq!(restored.header, "/brav");
}

#[test]
fn git_filters_keep_status_paths_and_commit_rows_as_their_matching_fields() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("src")).unwrap();
    fs::write(fixture.0.join("src/École.rs"), "first\n").unwrap();
    fs::write(fixture.0.join("other.txt"), "other\n").unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Zess Tests",
            "-c",
            "user.email=zess@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "Add École",
        ],
    ] {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&fixture.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fs::write(fixture.0.join("src/École.rs"), "second\n").unwrap();
    fs::write(fixture.0.join("other.txt"), "changed\n").unwrap();
    fs::create_dir(fixture.0.join("src2")).unwrap();
    fs::write(fixture.0.join("src2/École.rs"), "untracked\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    settle(&mut session);
    session.input("/");
    for (kind, value) in [
        (Plain, " M src/École"),
        (Glob, "**/École.rs"),
        (Glob, "src/*.rs"),
        (Regex, "^ M src/École\\.rs$"),
        (Regex, "^src/École\\.rs$"),
    ] {
        query(&mut session, kind, value);
        let ids = session.client_state.views[&session.client_state.focus].item_ids();
        assert!(ids.iter().any(|id| id == "file:src/École.rs"), "{value}");
        assert!(!ids.iter().any(|id| id == "file:other.txt"), "{value}");
    }
    for value in [r"./src \.rs$", r"./src ^ M src/École\.rs$"] {
        query(&mut session, Regex, value);
        let ids = session.client_state.views[&session.client_state.focus].item_ids();
        assert!(ids.iter().any(|id| id == "file:src/École.rs"), "{value}");
        assert!(!ids.iter().any(|id| id == "file:src2/École.rs"), "{value}");
    }
    query(&mut session, Plain, "école");
    assert_eq!(
        session.client_state.views[&session.client_state.focus].item_ids(),
        [] as [std::string::String; 0]
    );
    session.input("Enter");
    session.command("git.page-history").unwrap();
    settle(&mut session);
    session.input("/");
    for (kind, value) in [
        (Plain, "Add École"),
        (Glob, "*Add École"),
        (Regex, "^[0-9a-f]{8} Add École$"),
    ] {
        query(&mut session, kind, value);
        assert_eq!(
            session.client_state.views[&session.client_state.focus]
                .item_ids()
                .len(),
            1,
            "{value}"
        );
    }
    session.input("Enter");
    session.input("Enter");
    settle(&mut session);
    session.input("/");
    query(&mut session, Plain, "./src");
    assert_eq!(
        session.client_state.views[&session.client_state.focus].item_ids(),
        [] as [std::string::String; 0]
    );
    for (kind, value) in [
        (Plain, "A src/École"),
        (Glob, "**/École.rs"),
        (Glob, "src/*.rs"),
        (Regex, "^A src/École\\.rs$"),
        (Regex, "^src/École\\.rs$"),
    ] {
        query(&mut session, kind, value);
        let ids = session.client_state.views[&session.client_state.focus].item_ids();
        assert!(ids.iter().any(|id| id == "file:src/École.rs"), "{value}");
        assert!(!ids.iter().any(|id| id == "file:other.txt"), "{value}");
        assert!(
            session.client_state.views[&session.client_state.focus]
                .location
                .display
                .header
                .starts_with("Commit › ")
        );
        assert!(
            !session.client_state.views[&session.client_state.focus]
                .location
                .display
                .header
                .contains(value)
        );
    }
}

#[test]
fn closing_help_restores_the_filter_draft_and_allows_input_to_continue() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("Alpha.rs"), "alpha").unwrap();
    fs::write(fixture.0.join("beta.rs"), "beta").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("/");
    query(&mut session, Plain, "Alpha");
    query(&mut session, Regex, "[");
    session.command("help").unwrap();
    session.execute_command("help.close", &json!({})).unwrap();
    assert_eq!(session.client_state.focus, source);
    let prompt = session.active_prompt().unwrap();
    assert!(matches!(prompt.query(), Some((Regex, "["))));
    assert!(prompt.error.is_some());
    assert_eq!(
        session.client_state.views[&source].location.mode,
        ModeId::FILTER
    );
    assert_eq!(session.client_state.views[&source].item_ids(), ["Alpha.rs"]);
    session.input("C-u");
    for key in ["b", "e", "t", "a"] {
        session.input(key);
    }
    assert_eq!(session.client_state.views[&source].item_ids(), ["beta.rs"]);
    session.input("Enter");
    assert!(session.client_state.prompt.is_none());
    assert_eq!(
        session.client_state.views[&source].location.mode,
        ModeId::NORMAL
    );
}

#[test]
fn splitting_after_filter_input_clones_normal_mode_and_the_last_valid_filter() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("Alpha.rs"), "alpha").unwrap();
    fs::write(fixture.0.join("beta.rs"), "beta").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("/");
    query(&mut session, Plain, "Alpha");
    session.command("vsplit").unwrap();
    assert!(session.client_state.prompt.is_none());
    assert_eq!(session.client_state.views.values().count(), 2);
    for view in session.client_state.views.values() {
        assert_eq!(view.location.mode, ModeId::NORMAL);
        assert_eq!(view.item_ids(), ["Alpha.rs"]);
    }
}
