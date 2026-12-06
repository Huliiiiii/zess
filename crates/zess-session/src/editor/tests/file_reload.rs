use super::*;

fn contents(session: &Session, buffer: BufferId) -> String {
    match &session.buffers[&buffer] {
        Buffer::Text(text) => text.text(),
        _ => panic!("expected a file buffer"),
    }
}

#[test]
fn a_queued_reload_rejects_a_clean_save_as_that_changed_the_path_without_changing_the_version() {
    let fixture = Fixture::new();
    let path = fixture.write("before.txt", "original\n");
    let renamed = fixture.0.join("after.txt");
    let mut session = fixture.session(std::slice::from_ref(&path));
    let buffer_id = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    let before = session.document_snapshot(buffer_id).unwrap();
    let version = session
        .save_document(buffer_id, before.version, Some(renamed.to_str().unwrap()))
        .unwrap();
    assert_eq!(version, before.version);
    fs::write(&renamed, "new content on disk\n").unwrap();

    let action = |path| zess_protocol::CommandAction::ReloadDocument {
        buffer_id,
        path,
        version,
    };
    assert!(matches!(
        session.begin_operation("stale-reload", &action(before.path.unwrap())),
        Some(zess_protocol::CommandOutcome::Failed { error }) if error.message.contains("buffer path changed")
    ));
    assert_eq!(contents(&session, buffer_id), "original\n");
    let moved = session.document_snapshot(buffer_id).unwrap();
    assert_eq!(moved.path.as_deref(), renamed.to_str());

    assert!(matches!(
        session.begin_operation("current-reload", &action(moved.path.unwrap())),
        Some(zess_protocol::CommandOutcome::DocumentReloaded { buffer_id: reloaded, version: refreshed, .. })
            if reloaded == buffer_id && refreshed > version
    ));
    assert_eq!(contents(&session, buffer_id), "new content on disk\n");
}

#[test]
fn watching_a_new_file_reports_no_reload_error_and_loads_external_creation() {
    let fixture = Fixture::new();
    let path = fixture.0.join("new.txt");
    let mut session = fixture.session(std::slice::from_ref(&path));
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    let read_pending = |session: &mut Session| {
        session.services.borrow_mut().call_script(
            &mut zess_services::ScriptJobs::default(),
            "service.stats",
            &json!({}),
        )["jobs"]
            != 0
    };
    wait_until(&mut session, read_pending);
    wait_until(&mut session, |session| !read_pending(session));
    assert!(
        session.client_state.status.is_empty(),
        "{}",
        session.client_state.status
    );
    assert_eq!(contents(&session, buffer), "");

    fs::write(&path, "created externally\n").unwrap();
    wait_until(&mut session, |session| {
        contents(session, buffer) == "created externally\n"
    });
}

#[test]
fn external_changes_refresh_clean_files_without_changing_the_view() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "first\nunchanged\nlast\n").unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));
    let view = session.client_state.focus;
    let buffer = session.client_state.views[&view].location.buffer;
    session.input("j");
    fs::write(&path, "new\nfirst\nunchanged\nlast\n").unwrap();

    wait_until(&mut session, |session| {
        contents(session, buffer) == "new\nfirst\nunchanged\nlast\n"
    });

    assert_eq!(session.client_state.focus, view);
    assert_eq!(session.client_state.views[&view].location.buffer, buffer);
    let Buffer::Text(text) = &session.buffers[&buffer] else {
        unreachable!()
    };
    assert!(!text.modified());
    assert_eq!(text.view(view).cursor(), (2, 0));
    session.command("w").unwrap();
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "new\nfirst\nunchanged\nlast\n"
    );
}

#[test]
fn local_edits_delay_external_changes_until_undo_restores_the_saved_file() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "original\n").unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    let sentinel = fixture.0.join("sentinel.txt");
    fs::write(&sentinel, "before\n").unwrap();
    let sentinel_buffer = session.load_file(&sentinel).unwrap();
    fs::write(&path, "external\n").unwrap();
    fs::write(&sentinel, "after\n").unwrap();

    wait_until(&mut session, |session| {
        contents(session, sentinel_buffer) == "after\n"
    });
    assert_eq!(contents(&session, buffer), "!original\n");
    session.input("u");
    wait_until(&mut session, |session| {
        contents(session, buffer) == "external\n"
    });
    assert!(!session.modified());
}

#[test]
fn deleting_a_file_keeps_its_contents_and_recreation_refreshes_it() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "original\n").unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    fs::remove_file(&path).unwrap();
    let missing_file = fs::read_to_string(&path).unwrap_err();
    let expected_error = format!("file reload: read {}: {missing_file}", path.display());
    wait_until(&mut session, |session| {
        session.client_state.status.to_string() == expected_error
    });
    assert_eq!(contents(&session, buffer), "original\n");

    fs::write(&path, "recreated\n").unwrap();
    wait_until(&mut session, |session| {
        contents(session, buffer) == "recreated\n"
    });
}

#[test]
fn separate_file_layers_keep_local_edits_when_the_same_file_changes() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "original\n").unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));
    let parent = session.client_state.focus;
    let original = session.client_state.views[&parent].location.buffer;
    session.open_file_layer(parent, "note.txt", 0).unwrap();
    let layer = session.client_state.focus;
    let copy = session.client_state.views[&layer].location.buffer;
    assert_ne!(original, copy);
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    fs::write(&path, "external\n").unwrap();

    wait_until(&mut session, |session| {
        contents(session, original) == "external\n"
    });
    assert_eq!(contents(&session, copy), "!original\n");
    assert_eq!(session.client_state.focus, layer);
    session.input("u");
    wait_until(&mut session, |session| {
        contents(session, copy) == "external\n"
    });
}

#[test]
fn write_quit_retains_edits_when_the_file_has_changed_on_disk() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "original\n");
    let mut session = fixture.session(std::slice::from_ref(&path));
    let view = session.client_state.focus;
    let buffer = session.client_state.views[&view].location.buffer;
    session
        .execute_command("text.insert", &Value::Null)
        .unwrap();
    session.input("!");
    session
        .execute_command("text.escape", &Value::Null)
        .unwrap();

    let modified_at = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, "external\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified_at)
        .unwrap();

    let error = session.command("wq").unwrap_err();
    assert!(format!("{error:#}").contains("file changed on disk"));
    assert_eq!(fs::read_to_string(path).unwrap(), "external\n");
    assert_eq!(session.client_state.focus, view);
    assert_eq!(session.client_state.views[&view].location.buffer, buffer);
    assert_eq!(contents(&session, buffer), "!original\n");
    assert!(session.modified());
}

#[test]
fn saving_a_stale_file_layer_preserves_the_other_buffers_write() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "original\n");
    let mut session = fixture.session(std::slice::from_ref(&path));
    let parent = session.client_state.focus;
    let buffer_id = session.client_state.views[&parent].location.buffer;
    session
        .execute_command("text.insert", &Value::Null)
        .unwrap();
    session.input("a");
    session
        .execute_command("text.escape", &Value::Null)
        .unwrap();
    session.open_file_layer(parent, "note.txt", 0).unwrap();
    let layer_buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    assert_ne!(buffer_id, layer_buffer);
    session
        .execute_command("text.insert", &Value::Null)
        .unwrap();
    session.input("b");
    session
        .execute_command("text.escape", &Value::Null)
        .unwrap();

    let Buffer::Text(text) = &session.buffers[&buffer_id] else {
        unreachable!()
    };
    let version = text.document_version();
    let saved = session.save_document(buffer_id, version, None).unwrap();
    assert!(saved > version);

    let error = session.command("w").unwrap_err();
    assert!(format!("{error:#}").contains("file changed on disk"));
    assert_eq!(fs::read_to_string(path).unwrap(), "aoriginal\n");
    assert_eq!(contents(&session, layer_buffer), "boriginal\n");
}

#[test]
fn writing_a_new_file_preserves_contents_created_after_opening() {
    let fixture = Fixture::new();
    let path = fixture.0.join("new.txt");
    let mut session = fixture.session(std::slice::from_ref(&path));
    session
        .execute_command("text.insert", &Value::Null)
        .unwrap();
    session.input("!");
    session
        .execute_command("text.escape", &Value::Null)
        .unwrap();
    fs::write(&path, "external\n").unwrap();

    let error = session.command("w").unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "external\n");
    assert!(session.modified());
}

#[test]
fn hidden_files_continue_observing_external_changes() {
    let fixture = Fixture::new();
    let path = fixture.0.join("hidden.txt");
    fs::write(&path, "original\n").unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    session.command("new").unwrap();
    assert!(
        session
            .client_state
            .views
            .values()
            .all(|view| view.location.buffer != buffer)
    );
    fs::write(&path, "external\n").unwrap();

    wait_until(&mut session, |session| {
        contents(session, buffer) == "external\n"
    });
    session.command(&format!("buffer {buffer}")).unwrap();
    let view = session.client_state.focus;
    assert_eq!(session.client_state.views[&view].location.buffer, buffer);
    let snapshot = view_snapshot(&mut session, view);
    let line = &text_lines(&snapshot.content)[0];
    assert_eq!(line.line, 0);
    assert_eq!(line.text, "external\n");
}

#[test]
fn saving_under_a_new_name_stops_observing_the_old_file() {
    let fixture = Fixture::new();
    let path = fixture.0.join("old.txt");
    fs::write(&path, "original\n").unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    fs::write(&path, "old change\n").unwrap();
    session.command("w new.txt").unwrap();
    fs::write(&path, "obsolete\n").unwrap();
    fs::write(fixture.0.join("new.txt"), "new change\n").unwrap();

    wait_until(&mut session, |session| {
        contents(session, buffer) == "new change\n"
    });
    assert_eq!(fs::read_to_string(path).unwrap(), "obsolete\n");
}

#[test]
fn files_outside_the_workspace_are_observed() {
    let workspace = Fixture::new();
    let external = Fixture::new();
    let path = external.0.join("note.txt");
    fs::write(&path, "original\n").unwrap();
    let mut session = workspace.session(std::slice::from_ref(&path));
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    fs::write(&path, "external\n").unwrap();
    wait_until(&mut session, |session| {
        contents(session, buffer) == "external\n"
    });
}
