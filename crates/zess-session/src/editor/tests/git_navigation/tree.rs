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
fn directory_navigation_keeps_tree_selection_and_opens_leaf_diffs() {
    let fixture = nested_files();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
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
    session.input("e");
    assert_eq!(session.client_state.focus, source);
    assert!(session.client_state.views.child(source).is_none());
    session.input("l");
    assert_eq!(selected_row(&session, source).text, "▾ nested");
    session.input("l");
    assert_eq!(selected_row(&session, source).id, "file:src/nested/b.rs");
    session.input("Enter");
    settle(&mut session);
    let target = session.preview_target(source).unwrap();
    assert_eq!(session.client_state.focus, target);
    let Buffer::PreviewDiff { diff, .. } =
        &session.buffers[&session.client_state.views[&target].location.buffer]
    else {
        panic!("expected diff")
    };
    let blob = git(&fixture, &["hash-object", "src/nested/b.rs"]);
    assert_eq!(
        diff.raw,
        format!(
            "diff --git a/src/nested/b.rs b/src/nested/b.rs\nnew file mode 100644\nindex 0000000..{}\n--- /dev/null\n+++ b/src/nested/b.rs\n@@ -0,0 +1 @@\n+content of src/nested/b.rs\n",
            &blob[..7]
        )
    );
    input_command(&mut session, "q");
    assert_eq!(session.client_state.focus, source);
    session.input("h");
    session.input("Enter");
    settle(&mut session);
    assert_eq!(selected_row(&session, source).text, "▾ nested");
    assert_eq!(
        session.client_state.focus,
        session.preview_target(source).unwrap()
    );
    input_command(&mut session, "q");
    session.input("h");
    assert_eq!(selected_row(&session, source).text, "▸ nested");
    assert_eq!(session.client_state.focus, source);
    session.input("h");
    assert_eq!(selected_row(&session, source).text, "▾ src");
}

#[test]
fn split_views_keep_independent_tree_expansion_after_refresh_and_reload() {
    let fixture = nested_files();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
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
    for command in ["git.refresh", "config-reload"] {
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
    session.command("git").unwrap();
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
fn switching_from_changes_to_commit_files_shows_the_committed_tree_and_counts() {
    let fixture = nested_files();
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "nested files"]);
    fs::write(fixture.0.join("src/a.rs"), "changed\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    let selected = selected_row(&session, source);
    assert_eq!(selected.id, "file:src/a.rs");
    assert_eq!(trailing_text(selected), "+1 -1");
    for key in ["C-w", "2", "Enter"] {
        session.input(key);
        settle(&mut session);
    }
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
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    assert_eq!(selected_row(&session, source).text, "note.txt");
    assert_eq!(trailing_text(selected_row(&session, source)), "+1 -1");
    session.command("vsplit").unwrap();
    let split = session.client_state.focus;
    settle(&mut session);
    fs::write(&path, "historical\nextra\nsecond\n").unwrap();
    wait_until(&mut session, |session| {
        [source, split].into_iter().all(|view| {
            session.client_state.views[&view]
                .location
                .display
                .rows
                .iter()
                .any(|row| row.text == "note.txt" && trailing_text(row) == "+2 -0")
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
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    settle(&mut session);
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
