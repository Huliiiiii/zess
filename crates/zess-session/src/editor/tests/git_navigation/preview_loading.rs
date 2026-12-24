use super::*;

#[test]
fn reading_a_refreshed_diff_focuses_the_preview_when_it_is_published() {
    let fixture = nested_changes();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    for key in ["g", "e"] {
        session.input(key);
    }
    settle(&mut session);
    assert_eq!(
        session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .unwrap()
            .members
            .len(),
        2
    );

    session.command("git.refresh").unwrap();
    session.command("git.preview").unwrap();
    settle(&mut session);

    assert!(
        session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .unwrap()
            .members
            .iter()
            .any(|member| member.view().unwrap().id == session.client_state.focus)
    );
    input_command(&mut session, "q");
    assert_eq!(session.client_state.focus, source);
    session.dispatch(source, "tick", Value::Null).unwrap();
    assert_eq!(session.client_state.focus, source);
}

#[test]
fn continuous_file_navigation_preserves_the_entire_previous_diff_group() {
    let fixture = nested_changes();
    let config = fixture.0.join(".git/preview-config.w");
    fs::write(&config, "configure\n  editor\n    preview-debounce-ms 0\n").unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    session.command("git").unwrap();
    settle(&mut session);
    for key in ["g", "e"] {
        session.input(key);
    }
    settle(&mut session);
    let source = session.client_state.focus;
    assert_eq!(selected_row(&session, source).id, "file:dir/modified.txt");
    assert_eq!(
        session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .unwrap()
            .members
            .len(),
        2
    );
    let previous = session
        .client_state
        .views
        .page(source)
        .previews
        .as_ref()
        .unwrap()
        .members
        .iter()
        .map(|member| {
            let buffer = session.client_state.views[&member.view().unwrap().id]
                .location
                .buffer;
            let Buffer::PreviewDiff { diff, .. } = &session.buffers[&buffer] else {
                panic!("expected a diff preview");
            };
            (member.view().unwrap().id, buffer, diff.raw.clone())
        })
        .collect::<Vec<_>>();
    fs::write(
        &config,
        "configure\n  editor\n    preview-debounce-ms 60000\n",
    )
    .unwrap();
    session.command("config-reload").unwrap();
    let before = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    )["next_handle"]
        .as_u64()
        .unwrap();

    // Right on a leaf starts the debounce interval without changing the preview target.
    for (key, file) in [
        ("l", "file:dir/modified.txt"),
        ("k", "file:dir/nested/deleted.txt"),
        ("k", "file:dir/nested/deeper/new.txt"),
        ("j", "file:dir/nested/deleted.txt"),
    ] {
        session.input(key);
        session.dispatch(source, "tick", Value::Null).unwrap();
        assert_eq!(selected_row(&session, source).id, file);
        assert_eq!(
            session
                .client_state
                .views
                .page(source)
                .previews
                .as_ref()
                .unwrap()
                .members
                .len(),
            previous.len(),
            "key={key}, selection={}",
            selected_row(&session, source).id,
        );
        for (view, buffer, text) in &previous {
            assert_eq!(session.client_state.views[view].location.buffer, *buffer);
            let Buffer::PreviewDiff { diff, .. } = &session.buffers[buffer] else {
                panic!("navigation replaced the previous diff");
            };
            assert_eq!(&diff.raw, text);
        }
    }
    let after = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    )["next_handle"]
        .as_u64()
        .unwrap();
    assert_eq!(after, before + 1);
    assert_eq!(session.client_state.focus, source);
}
