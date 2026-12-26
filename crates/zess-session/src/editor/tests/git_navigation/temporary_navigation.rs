use super::*;

#[test]
fn temporary_file_previews_reject_buffer_switches_and_window_splits() {
    for browser in ["files", "git-commit-files"] {
        let (fixture, path) = repository();
        let mut session = fixture.session(&[path]);
        let editor = session.client_state.views[&session.client_state.focus]
            .location
            .buffer;
        session.command("files").unwrap();
        settle(&mut session);
        session.input("j");
        settle(&mut session);
        let root = session.client_state.focus;
        session.input("e");
        let layer = session.client_state.focus;
        let temporary = session.client_state.views[&layer].location.buffer;
        if browser == "files" {
            session.command("files").unwrap();
            settle(&mut session);
        } else {
            open_commit_files(&mut session);
        }
        let browser_buffer = session.client_state.views[&layer].location.buffer;
        session.focus_preview(session.client_state.focus).unwrap();
        let preview = session.client_state.focus;
        if browser == "git-commit-files" {
            assert_ne!(preview, layer);
        } else {
            assert_eq!(preview, layer);
        }
        let buffers = session.buffers.keys().copied().collect::<HashSet<_>>();
        let views = session
            .client_state
            .views
            .iter()
            .map(|(id, _)| id)
            .copied()
            .collect::<HashSet<_>>();
        for command in [
            "bn",
            "bp",
            "new",
            "edit note.txt",
            &format!("buffer {editor}"),
            "vsplit",
            "hsplit",
        ] {
            assert!(session.command(command).is_err(), "{browser}: {command}");
            assert_eq!(session.client_state.focus, preview);
            assert_eq!(session.client_state.views.parent(layer), Some(root));
            assert_eq!(session.client_state.views.child(root), Some(layer));
            assert_eq!(
                session.buffers.keys().copied().collect::<HashSet<_>>(),
                buffers
            );
            assert_eq!(
                session
                    .client_state
                    .views
                    .iter()
                    .map(|(id, _)| id)
                    .copied()
                    .collect::<HashSet<_>>(),
                views
            );
        }
        session.command("q").unwrap();
        if browser == "git-commit-files" {
            assert_eq!(session.client_state.focus, layer);
            assert_eq!(
                session.client_state.views[&layer].location.buffer,
                browser_buffer
            );
            session.command("q").unwrap();
        }
        assert_eq!(session.client_state.focus, layer);
        assert_eq!(
            session.client_state.views[&layer].location.buffer,
            temporary
        );
        session.command("q").unwrap();
        assert_eq!(session.client_state.focus, root);
        assert!(!session.exiting());
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The scenario follows one unsaved buffer through a browser round trip and verifies its text, selection, save, and eventual release."
)]
fn closing_a_browser_returns_to_the_unsaved_temporary_file() {
    for command in ["files", "git-commit-files"] {
        let (fixture, path) = repository();
        let mut session = fixture.session(&[]);
        session.resize(160, 24);
        session.command("files").unwrap();
        settle(&mut session);
        let root = session.client_state.focus;
        let layout = panes(&session);
        session.input("j");
        settle(&mut session);
        session.input("e");
        let layer = session.client_state.focus;
        let temporary = session.client_state.views[&layer].location.buffer;
        for key in ["i", "!", "Esc"] {
            session.input(key);
        }
        let selection = serde_json::to_value(
            session
                .buffers
                .get_mut(&temporary)
                .unwrap()
                .text()
                .unwrap()
                .selections(layer),
        )
        .unwrap();
        let buffers = session.buffers.keys().copied().collect::<HashSet<_>>();

        if command == "files" {
            session.command("files").unwrap();
            settle(&mut session);
        } else {
            open_commit_files(&mut session);
        }
        assert_eq!(
            session.client_state.focus, layer,
            "{}",
            session.client_state.status
        );
        assert_eq!(session.client_state.views.parent(layer), Some(root));
        assert_eq!(session.client_state.views.child(root), Some(layer));
        let (id, text) = if command == "files" {
            ("note.txt", "  note.txt")
        } else {
            ("file:note.txt", "note.txt")
        };
        assert_eq!(
            session.client_state.views[&layer]
                .location
                .display
                .rows
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .text,
            text
        );
        assert!(
            session
                .client_state
                .views
                .page(layer)
                .previews
                .as_ref()
                .is_some(),
            "{}",
            session.client_state.status
        );
        let browser = session.client_state.views[&layer].location.buffer;
        session.command("buffers").unwrap();
        let candidates = session
            .client_state
            .status
            .message
            .split_whitespace()
            .map(|id| id.parse::<u64>().unwrap())
            .collect::<Vec<_>>();
        assert!(!candidates.contains(&temporary));
        assert!(!candidates.contains(&browser));
        assert_eq!(panes(&session), layout);

        session.focus_preview(session.client_state.focus).unwrap();
        session.command("q").unwrap();
        if command == "git-commit-files" {
            assert_eq!(session.client_state.focus, layer);
            assert_eq!(session.client_state.views[&layer].location.buffer, browser);
            session.command("q").unwrap();
        }
        assert!(!session.exiting());
        assert_eq!(session.client_state.focus, layer);
        assert_eq!(
            session.client_state.views[&layer].location.buffer,
            temporary
        );
        let text = session.buffers.get_mut(&temporary).unwrap().text().unwrap();
        assert_eq!(text.text(), "!working\n");
        assert_eq!(
            serde_json::to_value(text.selections(layer)).unwrap(),
            selection
        );
        assert!(text.modified());
        assert_eq!(
            session.buffers.keys().copied().collect::<HashSet<_>>(),
            buffers
        );
        assert!(session.command("q").is_err());
        session.command("w").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "!working\n");
        session.command("q").unwrap();
        assert!(!session.exiting());
        assert_eq!(session.client_state.focus, root);
        assert!(!session.buffers.contains_key(&temporary));
        assert_eq!(panes(&session), layout);
        session.command("q").unwrap();
        assert!(!session.exiting());
        session.command("q").unwrap();
        assert!(!session.exiting());
    }
}

#[test]
fn git_page_and_commit_navigation_preserve_the_temporary_file_return_point() {
    let (fixture, _) = repository();
    let mut session = fixture.session(&[]);
    session.resize(160, 24);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("j");
    settle(&mut session);
    session.input("e");
    let layer = session.client_state.focus;
    let temporary = session.client_state.views[&layer].location.buffer;
    let buffers = session.buffers.keys().copied().collect::<HashSet<_>>();
    open_history(&mut session);
    assert_eq!(
        selected_row(&session, layer).id,
        git(&fixture, &["rev-parse", "HEAD"])
    );
    let history = session.client_state.views[&layer].location.buffer;
    session.input("Enter");
    settle(&mut session);
    assert_eq!(selected_row(&session, layer).id, "file:note.txt");
    session.input("Esc");
    settle(&mut session);
    assert_eq!(session.client_state.views[&layer].location.buffer, history);
    session.input("Enter");
    settle(&mut session);
    let commit = session.client_state.views[&layer].location.buffer;
    assert_eq!(selected_row(&session, layer).id, "file:note.txt");

    session.focus_preview(session.client_state.focus).unwrap();
    session.command("q").unwrap();
    assert_eq!(session.client_state.focus, layer);
    assert_eq!(session.client_state.views[&layer].location.buffer, commit);
    session.command("q").unwrap();
    assert_eq!(
        session.client_state.views[&session.client_state.focus]
            .location
            .buffer,
        temporary
    );
    assert_eq!(session.client_state.focus, layer);
    assert!(!session.exiting());
    assert_eq!(
        session.buffers.keys().copied().collect::<HashSet<_>>(),
        buffers
    );
    let text = session.buffers.get_mut(&temporary).unwrap().text().unwrap();
    assert_eq!(text.path(), Some(fixture.0.join("note.txt").as_path()));
    assert_eq!(text.text(), "working\n");
}

#[test]
fn reopening_a_browser_from_its_preview_keeps_the_temporary_file_return_point() {
    let (fixture, _) = repository();
    let mut session = fixture.session(&[]);
    session.resize(160, 24);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("j");
    settle(&mut session);
    session.input("e");
    let layer = session.client_state.focus;
    let temporary = session.client_state.views[&layer].location.buffer;
    open_commit_files(&mut session);
    session.focus_preview(session.client_state.focus).unwrap();
    let preview = session.client_state.focus;
    assert_ne!(preview, layer, "{}", session.client_state.status);
    assert!(
        session
            .visible_rectangles()
            .iter()
            .any(|(id, _)| *id == RenderTarget::View(preview))
    );
    let Buffer::PreviewDiff { path, diff } =
        &session.buffers[&session.client_state.views[&preview].location.buffer]
    else {
        panic!("expected temporary file diff preview")
    };
    assert_eq!(path, "note.txt");
    assert_eq!(
        diff.raw,
        format!(
            "{}\n",
            git(
                &fixture,
                &[
                    "show",
                    "--format=",
                    "--no-ext-diff",
                    "--no-textconv",
                    "HEAD",
                    "--",
                    "note.txt"
                ]
            )
        )
    );
    session.command("files").unwrap();
    settle(&mut session);
    assert_eq!(session.client_state.focus, layer);
    assert!(!session.client_state.views.contains_key(&preview));
    session.command("q").unwrap();
    assert_eq!(
        session.client_state.views[&layer].location.buffer,
        temporary
    );
    assert!(!session.exiting());
}
