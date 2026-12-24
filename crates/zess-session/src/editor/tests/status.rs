use super::*;

#[test]
fn an_external_file_has_a_readable_title_and_keeps_its_canonical_path() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let canonical = r"\\?\C:\Users\Fox\.ssh\config";
    let buffer = session.add_buffer(Buffer::Text(TextBuffer::new_with_path(
        "content",
        Path::new(canonical),
    )));
    session.switch_buffer(buffer).unwrap();
    session.resize(100, 12);
    let view = session.client_state.focus;
    let view = view_snapshot(&mut session, view);
    assert_eq!(view.title, r"C:\Users\Fox\.ssh\config");
    assert_eq!(
        session
            .document_snapshot(view.buffer_id)
            .unwrap()
            .path
            .as_deref(),
        Some(canonical),
    );
}

#[test]
fn a_status_component_can_fail_and_be_replaced_without_losing_buffer_edits() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r#"configure
  statusline text
    right '(dynamic-part)
register-statusline-component 'dynamic-part
  lambda : context
    if (get context 'modified #f)
      error "component failed"
      . "cached status"
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    session.resize(80, 10);
    let id = session.client_state.focus;
    let line = view_snapshot(&mut session, id).statusline.unwrap();
    assert_eq!(line.right[0].text, "cached status");
    for key in ["i", "x", "Esc"] {
        session.input(key);
    }
    assert!(view_snapshot(&mut session, id).statusline.is_none());
    assert!(
        session
            .client_state
            .status
            .to_string()
            .contains("component failed"),
        "{}",
        session.client_state.status
    );
    fs::write(
        &config,
        "configure\n  statusline text\n    right '(missing-component)\n",
    )
    .unwrap();
    let error = session.command("config-reload").unwrap_err();
    assert!(
        format!("{error:#}").contains("unknown statusline component missing-component"),
        "{error:#}"
    );
    fs::write(
        &config,
        "configure\n  statusline text\n    right '(\"reloaded status\")\n",
    )
    .unwrap();
    session.command("config-reload").unwrap();
    let line = view_snapshot(&mut session, id).statusline.unwrap();
    assert_eq!(line.right[0].text, "reloaded status");
    let Buffer::Text(text) = &session.buffers[&session.client_state.views
        [&session.client_state.focus]
        .location
        .buffer]
    else {
        panic!("text buffer was replaced");
    };
    assert_eq!(text.text(), "x");
}

#[test]
fn global_status_formats_follow_the_current_config_after_reload() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        "configure\n  status-formats\n    text \"A:{position}\"\n",
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    session.resize(80, 10);
    let id = session.client_state.focus;
    let line = view_snapshot(&mut session, id).statusline.unwrap();
    assert_eq!(line.right[0].text, "A:1:1");
    fs::write(
        &config,
        "configure\n  status-formats\n    text \"B:{selections}\"\n",
    )
    .unwrap();
    session.command("config-reload").unwrap();
    let line = view_snapshot(&mut session, id).statusline.unwrap();
    assert_eq!(line.right[0].text, "B:1");
    fs::write(
        &config,
        "configure\n  status-formats\n    text \"changed\"\n    pending \"{unknown}\"\n",
    )
    .unwrap();
    let error = session.command("config-reload").unwrap_err();
    assert!(
        format!("{error:#}").contains("unknown field {unknown}"),
        "{error:#}"
    );
    let line = view_snapshot(&mut session, id).statusline.unwrap();
    assert_eq!(line.right[0].text, "B:1");
    fs::write(&config, "").unwrap();
    session.command("config-reload").unwrap();
    let line = view_snapshot(&mut session, id).statusline.unwrap();
    assert_eq!(line.right[0].text, "1 sel  1:1  UTF-8");
}

#[test]
fn file_status_formats_reload_without_changing_legacy_status_text() {
    let fixture = Fixture::new();
    fixture.write("note.txt", "content");
    let config = fixture.write("config.w", "");
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    session.resize(100, 12);
    session.command("files").unwrap();
    settle(&mut session);
    let id = session.client_state.focus;
    let view = session.client_state.views.get_mut(&id).unwrap();
    view.location.selection = ItemSelection {
        primary: Some("note.txt".into()),
        selected: vec!["note.txt".into()],
        anchor: Some("note.txt".into()),
    };
    session.command("files.delete").unwrap();
    session.command("files.toggle_ignored").unwrap();
    settle(&mut session);
    let view = &session.client_state.views[&id];
    assert_eq!(view.location.display.status, "1 pending");
    assert_eq!(
        view.location.display.status_data,
        json!({"files": {"pending_count": 1}})
    );
    let line = view_snapshot(&mut session, id).statusline.unwrap();
    assert!(
        [&line.left, &line.center, &line.right]
            .into_iter()
            .flatten()
            .all(|span| !span.text.contains("ignored"))
    );
    assert_eq!(line.right[0].text, "1 pending · 1 selected / 2 items");
    assert!(line.left.iter().all(|span| !span.text.contains("[+]")));

    fs::write(&config, "configure\n  files\n    status-formats (obj 'pending \"P:{count}\" 'items \"{selected}/{items}\")\n").unwrap();
    session.command("config-reload").unwrap();
    settle(&mut session);
    let line = view_snapshot(&mut session, id).statusline.unwrap();
    assert_eq!(line.right[0].text, "P:1 · 1/2");
    assert_eq!(
        session.client_state.views[&id].location.display.status,
        "1 pending"
    );

    fs::write(&config, r#"require "zess/status"
register-statusline "legacy"
  lambda : context
    statusline ""
      hash-ref context 'plugin_status
      status-format context 'pending : hash 'count : hash-ref (hash-ref (hash-ref context 'plugin_status_data) 'files) 'pending_count
configure
  files
    statusline "legacy"
    status-formats (obj 'pending "queued={count}")
"#).unwrap();
    session.command("config-reload").unwrap();
    settle(&mut session);
    let line = view_snapshot(&mut session, id).statusline.unwrap();
    assert_eq!(line.center[0].text, "1 pending");
    assert_eq!(line.right[0].text, "queued=1");
}
