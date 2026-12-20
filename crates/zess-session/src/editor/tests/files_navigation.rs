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
