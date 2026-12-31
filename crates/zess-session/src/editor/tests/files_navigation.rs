use super::*;

#[test]
fn reopening_a_plugin_with_arguments_applies_the_new_request() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("a"), "first").unwrap();
    fs::write(fixture.0.join("z"), "last").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    assert_eq!(selected_row(&session, session.client_state.focus).id, "a");
    session
        .request(
            session.client_state.focus,
            HostRequest::OpenBuffer {
                focus: false,
                kind: "files".into(),
                argument: json!({"path":"z"}),
            },
        )
        .unwrap();
    settle(&mut session);
    assert_eq!(selected_row(&session, session.client_state.focus).id, "z");
}

#[test]
fn cancelling_a_directory_deletion_preserves_the_entire_plan_until_write_quit() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("folder")).unwrap();
    let child = fixture.write("folder/note", "keep until confirmed");
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let view = session.client_state.focus;
    let tree = session.client_state.views[&view].location.buffer;
    session.command("files.delete").unwrap();
    assert!(session.snapshot().prompt.is_none());
    session
        .dispatch(
            view,
            "layer_result",
            json!({"purpose":"create","text":"first","cancelled":false}),
        )
        .unwrap();

    input_command(&mut session, "wq");
    assert!(prompt_text(&mut session).contains("folder"));
    assert!(!fixture.0.join("first").exists());
    assert!(child.exists());
    session.input_result("Esc").unwrap();
    assert_eq!(session.client_state.views[&view].location.buffer, tree);
    assert!(session.modified());
    assert!(!fixture.0.join("first").exists());
    assert!(child.exists());

    input_command(&mut session, "wq");
    session.input_result("Enter").unwrap();
    assert!(fixture.0.join("first").exists());
    assert!(!fixture.0.join("folder").exists());
    assert!(!session.modified());
    assert!(
        session
            .client_state
            .views
            .get(&view)
            .is_none_or(|view| view.location.buffer != tree)
    );
}

#[test]
fn files_can_save_directory_deletions_without_confirmation_when_configured() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("folder")).unwrap();
    let config = fixture.write(
        "config.w",
        "configure\n  action files.delete\n    confirm #f\n",
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    session.command("files").unwrap();
    settle(&mut session);
    assert_eq!(
        selected_row(&session, session.client_state.focus).id,
        "folder"
    );
    session.command("files.delete").unwrap();
    session.command("w").unwrap();
    assert!(!fixture.0.join("folder").exists());
    assert!(session.snapshot().prompt.is_none());
}

#[test]
fn writing_a_file_deletion_does_not_require_recursive_delete_confirmation() {
    let fixture = Fixture::new();
    let note = fixture.write("note.txt", "content");
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.command("files.delete").unwrap();
    session.command("w").unwrap();
    assert!(!note.exists());
    assert!(session.snapshot().prompt.is_none());
}

#[test]
fn pending_file_operations_block_a_temporary_file_browser_from_closing() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "working\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("e");
    let layer = session.client_state.focus;
    let temporary = session.client_state.views[&layer].location.buffer;
    session.command("files").unwrap();
    settle(&mut session);
    for key in ["a", "n", "e", "w", ".", "t", "x", "t", "Enter"] {
        session.input(key);
    }
    assert!(!fixture.0.join("new.txt").exists());
    assert!(session.command("q").is_err());
    assert_eq!(session.client_state.focus, layer);
    assert_ne!(
        session.client_state.views[&layer].location.buffer,
        temporary
    );
    assert!(
        session.client_state.views[&layer]
            .location
            .display
            .rows
            .iter()
            .any(|row| row.id == "new.txt" && row.text == "  + new.txt [new, unsaved]")
    );
    session.command("w").unwrap();
    wait_until(&mut session, |_| fixture.0.join("new.txt").exists());
    settle(&mut session);
    session.command("q").unwrap();
    assert_eq!(
        session.client_state.views[&layer].location.buffer,
        temporary
    );
    assert!(!session.exiting());
}
