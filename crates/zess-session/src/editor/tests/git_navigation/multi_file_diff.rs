use super::*;

fn select_file_line(session: &mut Session, path: &str, content: &str) {
    let view = session.client_state.focus;
    let Buffer::PreviewDiff { diff, .. } =
        &session.buffers[&session.client_state.views[&view].location.buffer]
    else {
        panic!("expected diff");
    };
    let row = diff
        .index
        .rows
        .iter()
        .enumerate()
        .find(|(row, _)| {
            diff.file_at(*row)
                .is_some_and(|file| file.target.path == path)
                && diff.line(*row) == content
        })
        .unwrap()
        .0;
    let selection = &mut session
        .client_state
        .views
        .get_mut(&view)
        .unwrap()
        .location
        .diff_selection;
    *selection = diff::Selection::Line { head: None };
    assert!(selection.select_at(&diff.index, row, false));
}

fn matching_files() -> Fixture {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    fs::create_dir(fixture.0.join("dir")).unwrap();
    for path in ["dir/first.txt", "dir/second.txt"] {
        fs::write(fixture.0.join(path), "baseline\n").unwrap();
    }
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "baseline"]);
    fixture
}

#[test]
fn a_historical_directory_opens_the_selected_second_file_blob() {
    let fixture = matching_files();
    let oid = git(&fixture, &["rev-parse", "HEAD"]);
    let mut session = fixture.session(&[]);
    open_commit_files(&mut session);
    let source = session.client_state.focus;
    for key in ["g", "g"] {
        session.input(key);
    }
    settle(&mut session);
    assert_eq!(selected_row(&session, source).id, "directory:dir");
    session.input("Enter");
    settle(&mut session);
    let preview = session.client_state.focus;
    select_file_line(&mut session, "dir/second.txt", "+baseline");
    session.input("e");
    assert_eq!(session.client_state.focus, preview);
    settle(&mut session);
    let layer = session.client_state.focus;
    let Buffer::Snapshot { id, text } =
        &session.buffers[&session.client_state.views[&layer].location.buffer]
    else {
        panic!("expected snapshot: {}", session.client_state.status);
    };
    assert_eq!(id.commit, oid);
    assert_eq!(id.path, "dir/second.txt");
    assert_eq!(text.text(), "baseline\n");
    assert!(session.command("write").is_err());
    assert_eq!(session.client_state.views.parent(layer), Some(preview));
    session.command("quit").unwrap();
    assert_eq!(session.client_state.focus, preview);
    for key in ["g", "space"] {
        session.input(key);
    }
    settle(&mut session);
    assert_eq!(session.client_state.focus, source);
    let Buffer::Snapshot { id, text } =
        &session.buffers[&session.client_state.views[&source].location.buffer]
    else {
        panic!("expected snapshot");
    };
    assert_eq!(id.path, "dir/second.txt");
    assert_eq!(text.text(), "baseline\n");
}

#[test]
fn replacing_a_historical_diff_cancels_its_pending_source_read() {
    let fixture = matching_files();
    let mut session = fixture.session(&[]);
    open_commit_files(&mut session);
    let source = session.client_state.focus;
    session.command("git.commit-files.preview").unwrap();
    settle(&mut session);
    let preview = session.client_state.focus;
    session.input("e");
    assert!(session.client_state.pending_diff_source.is_some());
    session
        .request(
            source,
            HostRequest::Preview {
                path: "replacement".into(),
                content: PreviewContent::Text {
                    text: "replacement".into(),
                },
                focus: false,
            },
        )
        .unwrap();
    assert!(session.client_state.pending_diff_source.is_none());
    settle(&mut session);
    assert_eq!(session.client_state.focus, preview);
    assert!(session.client_state.views.child(preview).is_none());
    assert!(
        !session
            .buffers
            .values()
            .any(|buffer| matches!(buffer, Buffer::Snapshot { .. }))
    );
}

#[test]
fn replacing_a_shared_diff_cancels_source_reads_from_its_other_views() {
    let fixture = matching_files();
    let mut session = fixture.session(&[]);
    open_commit_files(&mut session);
    let source = session.client_state.focus;
    session.input("Enter");
    settle(&mut session);
    let original = session.client_state.focus;
    let buffer = session.client_state.views[&original].location.buffer;
    session.command("vsplit").unwrap();
    settle(&mut session);
    let independent = session.client_state.focus;
    assert_eq!(
        session.client_state.views[&independent].location.buffer,
        buffer
    );
    session.input("e");
    assert!(session.client_state.pending_diff_source.is_some());
    session
        .request(
            source,
            HostRequest::Preview {
                path: "replacement".into(),
                content: PreviewContent::Text {
                    text: "replacement".into(),
                },
                focus: false,
            },
        )
        .unwrap();
    assert_eq!(
        session.client_state.views[&original].location.buffer,
        buffer
    );
    assert_eq!(
        session.client_state.views[&independent].location.buffer,
        buffer
    );
    assert!(session.client_state.pending_diff_source.is_none());
    settle(&mut session);
    assert_eq!(session.client_state.focus, independent);
    assert!(session.client_state.views.child(independent).is_none());
    assert!(
        !session
            .buffers
            .values()
            .any(|buffer| matches!(buffer, Buffer::Snapshot { .. }))
    );
    let Buffer::PreviewText { text, .. } = &session.buffers[&buffer] else {
        panic!("expected shared replacement");
    };
    assert_eq!(text.text(), "replacement");
}

#[test]
fn script_diff_previews_open_their_explicit_source_path_without_git_metadata() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "prefix\nchanged\n").unwrap();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        r#"
require "zess/buffer"
require "zess/ui"
register-command "raw-diff" 'workspace "Read a patch with an explicit source file"
  lambda : argument
    request-preview "note.txt" (preview-diff "@@ -2 +2 @@\n-old\n+changed\n") #t
"#,
    )
    .unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    session.command("raw-diff").unwrap();
    let preview = session.client_state.focus;
    let buffer = session.client_state.views[&preview].location.buffer;
    let Buffer::PreviewDiff { diff, .. } = &session.buffers[&buffer] else {
        panic!("expected script diff");
    };
    assert!(diff.source.is_none());
    session.input("e");
    let editor = session.client_state.focus;
    let Buffer::Text(text) = &session.buffers[&session.client_state.views[&editor].location.buffer]
    else {
        panic!("expected file layer: {}", session.client_state.status);
    };
    assert_eq!(text.path(), Some(fixture.0.join("note.txt").as_path()));
    assert_eq!(text.view(editor).cursor().0, 1);
    session.command("quit").unwrap();
    assert_eq!(session.client_state.focus, preview);
    for key in ["g", "space"] {
        session.input(key);
    }
    let editor = session.client_state.focus;
    let Buffer::Text(text) = &session.buffers[&session.client_state.views[&editor].location.buffer]
    else {
        panic!("expected source editor: {}", session.client_state.status);
    };
    assert_eq!(text.path(), Some(fixture.0.join("note.txt").as_path()));
    assert_eq!(text.view(editor).cursor().0, 1);
    assert_eq!(text.text(), "prefix\nchanged\n");
}

#[test]
fn script_diff_sources_keep_the_ability_to_open_a_file_that_does_not_yet_exist() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        r#"
require "zess/buffer"
require "zess/ui"
register-command "raw-diff" 'workspace "Read a patch for an explicit new file"
  lambda : argument
    request-preview "new.txt" (preview-diff "@@ -0,0 +1 @@\n+new\n") #t
"#,
    )
    .unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    session.command("raw-diff").unwrap();
    let preview = session.client_state.focus;
    session.input("e");
    let layer = session.client_state.focus;
    assert_ne!(layer, preview);
    assert_eq!(session.client_state.views.parent(layer), Some(preview));
    let Buffer::Text(text) = &session.buffers[&session.client_state.views[&layer].location.buffer]
    else {
        panic!("expected empty file layer: {}", session.client_state.status);
    };
    assert_eq!(text.path(), Some(fixture.0.join("new.txt").as_path()));
    assert_eq!(text.text(), "");
    assert!(!fixture.0.join("new.txt").exists());
    session.command("quit").unwrap();
    assert_eq!(session.client_state.focus, preview);
    for key in ["g", "space"] {
        session.input(key);
    }
    let Buffer::Text(text) = &session.buffers[&session.client_state.views
        [&session.client_state.focus]
        .location
        .buffer]
    else {
        panic!(
            "expected empty source editor: {}",
            session.client_state.status
        );
    };
    assert_eq!(text.path(), Some(fixture.0.join("new.txt").as_path()));
    assert_eq!(text.text(), "");
    assert!(!fixture.0.join("new.txt").exists());
}
