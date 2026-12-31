use super::*;

fn nested_files() -> Fixture {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    fs::create_dir_all(fixture.0.join("src/nested")).unwrap();
    for path in ["src/a.rs", "src/nested/b.rs", "root.txt"] {
        fs::write(fixture.0.join(path), format!("content of {path}\n")).unwrap();
    }
    fixture
}

#[test]
fn directory_navigation_keeps_tree_selection() {
    let fixture = nested_files();
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);
    let source = session.client_state.focus;
    assert!(
        session.client_state.views[&source]
            .location
            .display
            .rows
            .iter()
            .any(|row| row.text == "▾ src" && row.depth == 0)
    );
    assert_eq!(selected_row(&session, source).id, "file:src/nested/b.rs");
    session.input("h");
    assert_eq!(selected_row(&session, source).text, "▾ nested");
    session.input("h");
    assert_eq!(selected_row(&session, source).text, "▸ nested");
    assert!(
        !session.client_state.views[&source]
            .location
            .display
            .rows
            .iter()
            .any(|row| row.id == "file:src/nested/b.rs")
    );
    session.input("l");
    assert_eq!(selected_row(&session, source).text, "▾ nested");
    session.input("l");
    assert_eq!(selected_row(&session, source).id, "file:src/nested/b.rs");
    session.input("h");
    session.input("h");
    assert_eq!(selected_row(&session, source).text, "▸ nested");
    assert_eq!(session.client_state.focus, source);
    session.input("h");
    assert_eq!(selected_row(&session, source).text, "▾ src");
}

#[test]
fn tree_motions_skip_open_subtrees_and_extend_the_selection_in_both_git_file_views() {
    let fixture = nested_files();
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "nested files"]);
    git(&fixture, &["rm", "--quiet", "-r", "src", "root.txt"]);
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);
    let source = session.client_state.focus;

    for open_commit in [false, true] {
        if open_commit {
            open_commit_files(&mut session);
        }
        session.input("2");
        session.input("A-o");
        assert_eq!(selected_row(&session, source).id, "directory:src");
        session.input("2");
        session.input("A-i");
        assert_eq!(selected_row(&session, source).id, "file:src/nested/b.rs");
        session.input("A-o");
        session.input("v");
        session.input("A-n");
        assert_eq!(selected_row(&session, source).id, "file:src/a.rs");
        assert_eq!(
            session.client_state.views[&source]
                .location
                .selection
                .selected,
            [
                "directory:src/nested",
                "file:src/nested/b.rs",
                "file:src/a.rs"
            ]
        );
        session.input("A-n");
        assert_eq!(selected_row(&session, source).id, "file:src/a.rs");
        session.input("A-p");
        assert_eq!(selected_row(&session, source).id, "directory:src/nested");
        session.input("Esc");
    }
}

#[test]
fn split_views_keep_independent_tree_expansion_after_refresh_and_reload() {
    let fixture = nested_files();
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("h");
    session.input("h");
    assert_eq!(selected_row(&session, source).text, "▸ nested");
    session.command("vsplit").unwrap();
    let split = session.client_state.focus;
    settle(&mut session);
    assert_eq!(selected_row(&session, split).text, "▸ nested");
    session.input("l");
    for command in ["git.sidebar.refresh", "config-reload"] {
        session.command(command).unwrap();
        settle(&mut session);
        assert_eq!(selected_row(&session, split).text, "▾ nested");
        assert_eq!(selected_row(&session, source).text, "▸ nested");
    }
    session.focus_view(source).unwrap();
    assert_eq!(selected_row(&session, source).text, "▸ nested");
}

#[test]
fn filtering_changes_keeps_the_matching_file_and_its_parent_directory() {
    let fixture = nested_changes();
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("/");
    for key in "modified".chars() {
        session.input(&key.to_string());
    }
    session.input("Enter");
    assert_eq!(selected_row(&session, source).id, "file:dir/modified.txt");
    let rows = &session.client_state.views[&source].location.display.rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, "directory:dir");
    assert_eq!(rows[1].id, "file:dir/modified.txt");
}

#[test]
fn opening_commit_files_shows_the_committed_tree_and_counts() {
    let fixture = nested_files();
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "nested files"]);
    fs::write(fixture.0.join("src/a.rs"), "changed\n").unwrap();
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);
    let source = session.client_state.focus;
    let selected = selected_row(&session, source);
    assert_eq!(selected.id, "file:src/a.rs");
    open_commit_files(&mut session);
    assert_eq!(session.client_state.focus, source);
    insta::assert_json_snapshot!(
        "commit_files_tree",
        session.client_state.views[&source].location.display.rows
    );
}

#[test]
fn external_file_changes_refresh_line_counts_in_both_views() {
    let (fixture, path) = repository();
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);
    let source = session.client_state.focus;
    assert_eq!(selected_row(&session, source).text, "note.txt");
    let counts = &session.client_state.views[&source].location.display.status["git"];
    assert_eq!(counts["additions"], 1);
    assert_eq!(counts["deletions"], 1);
    session.command("vsplit").unwrap();
    let split = session.client_state.focus;
    settle(&mut session);
    fs::write(&path, "historical\nextra\nsecond\n").unwrap();
    wait_until(&mut session, |session| {
        [source, split].into_iter().all(|view| {
            let counts = &session.client_state.views[&view].location.display.status["git"];
            counts["additions"] == 2 && counts["deletions"] == 0
        })
    });
    assert_eq!(selected_row(&session, source).style, "modified");
    assert_eq!(selected_row(&session, split).style, "modified");
}

#[test]
fn configured_git_colors_are_shared_by_counts_and_diff_lines() {
    use zess_ui::{StyleAttribute, StyleColor};

    let (fixture, _) = repository();
    git(&fixture, &["config", "--add", "color.diff.new", "blue"]);
    git(
        &fixture,
        &["config", "--add", "color.diff.new", "#abc bold"],
    );
    git(&fixture, &["config", "color.diff.old", "214 52 italic"]);
    git(&fixture, &["commit", "--quiet", "-am", "replace"]);
    let mut session = fixture.session(&[]);
    open_commit_files(&mut session);
    let snapshot = session.snapshot();
    let added = &snapshot.styles["git.added"];
    let deleted = &snapshot.styles["git.deleted"];
    assert_eq!(
        added.foreground,
        Some(StyleColor::Rgb {
            red: 170,
            green: 187,
            blue: 204
        })
    );
    assert_eq!(added.attributes, [StyleAttribute::Bold]);
    assert_eq!(deleted.foreground, Some(StyleColor::Indexed(214)));
    assert_eq!(deleted.background, Some(StyleColor::Indexed(52)));
    assert_eq!(deleted.attributes, [StyleAttribute::Italic]);
    for role in ["git.added", "git.deleted"] {
        let selected = &snapshot.styles[&format!("selection.{role}")];
        assert_eq!(selected.foreground, snapshot.styles[role].foreground);
        assert_eq!(selected.attributes, snapshot.styles[role].attributes);
        assert_eq!(selected.background, Some(StyleColor::Indexed(8)));
    }
    let source = session.client_state.focus;
    let view = snapshot
        .views
        .iter()
        .find(|view| view.view_id == source)
        .unwrap();
    let spans = item_rows(&view.content)
        .iter()
        .flat_map(|row| row.cells.iter().flatten())
        .collect::<Vec<_>>();
    for (text, role) in [("+1", "git.added"), ("-1", "git.deleted")] {
        assert!(
            spans
                .iter()
                .any(|span| span.text == text && span.style == role),
            "{text}, {role}"
        );
    }
    let target = session.preview_target(source).unwrap();
    session.focus_preview(session.client_state.focus).unwrap();
    session
        .execute_command("diff.select-hunk", &serde_json::json!({}))
        .unwrap();
    let view = view_snapshot(&mut session, target);
    let rows = item_rows(&view.content);
    for (text, role) in [("+working", "git.added"), ("-historical", "git.deleted")] {
        assert!(
            rows.iter().any(|row| row.text == text && row.style == role),
            "{text}, {role}"
        );
    }
    let Buffer::PreviewDiff { diff, .. } =
        &session.buffers[&session.client_state.views[&target].location.buffer]
    else {
        panic!("expected Git diff");
    };
    assert!(!diff.raw.contains('\u{1b}'));
}
