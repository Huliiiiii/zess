use super::*;

#[test]
fn file_operations_stage_and_unstage_without_replacing_the_working_copy() {
    let (fixture, path) = repository();
    fs::write(&path, "index\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    fs::write(&path, "worktree\n").unwrap();
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);
    let source = session.client_state.focus;
    assert_eq!(
        session.begin_operation(
            "unstage-file",
            &zess_protocol::CommandAction::Invoke {
                document: None,
                target: zess_protocol::CommandTarget::View {
                    view_id: source,
                    buffer_id: session.client_state.views[&source].location.buffer,
                },
                name: "git.sidebar.unstage".into(),
                argument: json!({}),
            }
        ),
        None
    );
    settle(&mut session);
    assert!(matches!(
        session.take_operation_completions().as_slice(),
        [(id, zess_protocol::CommandOutcome::GitUpdated { .. })] if id == "unstage-file"
    ));
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "historical");
    assert_eq!(fs::read_to_string(&path).unwrap(), "worktree\n");
    assert_eq!(session.client_state.focus, source);
    session.dispatch(source, "stage", Value::Null).unwrap();
    settle(&mut session);
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "worktree");
    assert_eq!(fs::read_to_string(&path).unwrap(), "worktree\n");
    assert_eq!(session.client_state.focus, source);
}

#[test]
fn the_selected_file_can_be_staged_when_line_counts_fail() {
    let (fixture, _) = repository();
    git(&fixture, &["update-index", "--split-index"]);
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);

    let source = session.client_state.focus;
    let status = &session.client_state.views[&source].location.display.status;
    assert_eq!(status["git"]["state"], "failed");
    let error = status["error"].as_str().unwrap();
    assert!(
        error.contains("count changed lines in working tree"),
        "{error}"
    );
    assert!(
        error.contains("unsupported mandatory extension: 'link'"),
        "{error}"
    );
    assert_eq!(selected_row(&session, source).id, "file:note.txt");

    session.dispatch(source, "stage", Value::Null).unwrap();
    settle(&mut session);
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "working");
}

#[test]
fn ignore_keys_apply_to_the_selected_directory_and_refresh_the_tree() {
    for (key, destination, message) in [
        ("g", ".gitignore", "Ignore rules added to .gitignore"),
        (
            "l",
            ".git/info/exclude",
            "Ignore rules added to repository-local info/exclude",
        ),
    ] {
        let (fixture, _) = repository();
        fs::create_dir(fixture.0.join("build cache")).unwrap();
        fs::write(fixture.0.join("build cache/result"), "output\n").unwrap();
        fs::write(fixture.0.join("keep.txt"), "keep\n").unwrap();
        let before = fs::read(fixture.0.join(destination)).unwrap_or_default();
        let mut session = fixture.session(&[]);
        open_git_sidebar(&mut session);
        settle(&mut session);
        session.input("g");
        session.input("g");
        session.input("i");
        assert_eq!(session.client_state.key_sequence.keys(), ["i"]);
        session.input(key);
        settle(&mut session);
        assert_eq!(session.client_state.status.message, message);
        let mut expected = before;
        expected.extend_from_slice(b"/build\\ cache/\n");
        assert_eq!(fs::read(fixture.0.join(destination)).unwrap(), expected);
        assert_eq!(
            git(&fixture, &["check-ignore", "build cache/result"]),
            "build cache/result"
        );
        assert!(
            session.client_state.views[&session.client_state.focus]
                .item_ids()
                .iter()
                .all(|id| id != "directory:build cache")
        );
        assert!(
            session.client_state.views[&session.client_state.focus]
                .item_ids()
                .iter()
                .any(|id| id == "file:keep.txt")
        );
        assert_eq!(git(&fixture, &["diff", "--cached", "--name-only"]), "");
        if key == "l" {
            assert!(!fixture.0.join(".gitignore").exists());
        }
    }
}

#[test]
fn discard_confirmation_can_be_cancelled_before_restoring_the_staged_copy() {
    let (fixture, path) = repository();
    fs::write(&path, "index\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    fs::write(&path, "worktree\n").unwrap();
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);
    let source = session.client_state.focus;
    let prompt = "Discard file changes (restore from index): \"note.txt\"";
    session.dispatch(source, "discard", Value::Null).unwrap();
    assert_eq!(prompt_text(&mut session), prompt);
    session.input("y");
    assert_eq!(prompt_text(&mut session), prompt);
    session.input("n");
    assert_eq!(prompt_text(&mut session), prompt);
    assert_eq!(fs::read_to_string(&path).unwrap(), "worktree\n");
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "index");
    session.input("Esc");
    assert!(session.snapshot().prompt.is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), "worktree\n");
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "index");
    session.dispatch(source, "discard", Value::Null).unwrap();
    session.input("Enter");
    settle(&mut session);
    assert_eq!(fs::read_to_string(&path).unwrap(), "index\n");
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "index");
}

#[test]
fn discard_ignores_the_global_submit_key_when_confirmation_is_remapped() {
    let scripts = Fixture::new();
    let config = scripts.write(
        "custom-key.w",
        "configure\n  keys confirmation prompt\n    \"Enter\" #f\n    \"v\" \"prompt.submit\"",
    );
    let (fixture, path) = repository();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    open_git_sidebar(&mut session);
    settle(&mut session);
    session
        .dispatch(session.client_state.focus, "discard", Value::Null)
        .unwrap();
    session.input("Enter");
    let snapshot = session.snapshot();
    let prompt = snapshot.prompt.unwrap();
    let owner = snapshot
        .views
        .iter()
        .find(|view| view.view_id == prompt.owner_view)
        .unwrap();
    assert_eq!(owner.key_scopes, ["confirmation"]);
    assert!(prompt.text.is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), "working\n");

    session.input("v");
    settle(&mut session);
    assert_eq!(fs::read_to_string(&path).unwrap(), "historical\n");
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "historical");
}

#[test]
fn history_has_no_file_mutation_bindings() {
    let (fixture, path) = repository();
    let mut session = fixture.session(&[]);
    open_history(&mut session);
    for key in ["s", "u", "d", "i", "g", "i", "l"] {
        session.input(key);
    }
    assert!(session.client_state.prompt.is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), "working\n");
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "historical");
}
