use super::*;

fn delayed_file_browser(fixture: &Fixture) -> Session {
    let workspace = fixture.0.join("workspace");
    fs::create_dir(&workspace).unwrap();
    for name in ["a", "b", "c"] {
        fs::write(workspace.join(name), name).unwrap();
    }
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        "configure\n  editor\n    preview-debounce-ms 60000\n  files\n    git-status #f\n",
    )
    .unwrap();
    let mut session = Session::new(workspace, &[], Some(config)).unwrap();
    session.resize(100, 24);
    session.command("files").unwrap();
    wait_until(&mut session, |session| {
        session.client_state.views[&session.client_state.focus]
            .item_ids()
            .len()
            == 3
    });
    session.snapshot();
    session
}

#[test]
fn item_jumps_load_the_selected_preview_without_waiting() {
    for (keys, expected) in [
        (vec!["g", "g"], "a"),
        (vec!["g", "e"], "c"),
        (vec!["2", "j"], "c"),
        (vec!["1", "j"], "b"),
        (vec!["C-d"], "c"),
        (vec!["g", "w", "a", "b"], "b"),
    ] {
        let fixture = Fixture::new();
        let mut session = delayed_file_browser(&fixture);
        let source = session.client_state.focus;
        for key in keys {
            session.input(key);
        }
        wait_until(&mut session, |session| {
            matches!(&session.buffers[&preview_buffer(session, source)],
                Buffer::PreviewText { text, .. } if text.text() == expected)
        });
    }
}

#[test]
fn single_item_navigation_restarts_the_delay_at_the_boundary() {
    let fixture = Fixture::new();
    let mut session = delayed_file_browser(&fixture);
    let source = session.client_state.focus;
    session.input("j");
    wait_until(&mut session, |session| {
        matches!(&session.buffers[&preview_buffer(session, source)],
            Buffer::PreviewText { text, .. } if text.text() == "b")
    });
    let previous = preview_buffer(&session, source);
    for _ in 0..2 {
        let before = session.client_state.views[&source].wake_at;
        session.input("j");
        assert_eq!(
            session.client_state.views[&source]
                .location
                .selection
                .primary
                .as_deref(),
            Some("c")
        );
        let after = session.client_state.views[&source].wake_at.unwrap();
        if let Some(before) = before {
            assert!(after > before);
        }
        assert!(after > Instant::now() + Duration::from_secs(50));
        assert_eq!(preview_buffer(&session, source), previous);
        assert!(matches!(&session.buffers[&previous],
            Buffer::PreviewText { text, .. } if text.text() == "b"));
        assert_eq!(
            session.services.borrow_mut().call_script(
                &mut zess_services::ScriptJobs::default(),
                "service.stats",
                &Value::Null
            )["jobs"],
            0
        );
    }
}

#[test]
fn a_cached_preview_is_shown_immediately_on_a_single_item_step() {
    let fixture = Fixture::new();
    let mut session = delayed_file_browser(&fixture);
    let source = session.client_state.focus;
    let _observation = session
        .services
        .borrow_mut()
        .observe_query(&zess_plugin::QueryWatch::FilePreview { path: "a".into() })
        .unwrap();
    wait_until(&mut session, |session| {
        matches!(&session.buffers[&preview_buffer(session, source)],
            Buffer::PreviewText { text, .. } if text.text() == "a")
    });
    session.input("j");
    wait_until(&mut session, |session| {
        matches!(&session.buffers[&preview_buffer(session, source)],
            Buffer::PreviewText { text, .. } if text.text() == "b")
    });

    session.input("k");
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .primary
            .as_deref(),
        Some("a")
    );
    assert!(
        matches!(&session.buffers[&preview_buffer(&session, source)],
        Buffer::PreviewText { text, .. } if text.text() == "a")
    );
}

#[test]
fn preview_debounce_configuration_survives_failed_reload() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        "configure\n  editor\n    preview-debounce-ms 275\n",
    )
    .unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    assert_eq!(
        session
            .scripts
            .as_ref()
            .unwrap()
            .editor_options()
            .preview_debounce,
        Duration::from_millis(275)
    );

    fs::write(&config, "configure\n  editor\n    preview-debounce-ms 0\n").unwrap();
    session.command("config-reload").unwrap();
    assert_eq!(
        session
            .scripts
            .as_ref()
            .unwrap()
            .editor_options()
            .preview_debounce,
        Duration::ZERO
    );

    fs::write(&config, "configure\n  editor\n    preview-debounce-ms -1\n").unwrap();
    let error = session.command("config-reload").unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        format!(
            "reload failed: load plugin {path}: {path}:1:1: Error: TypeMismatch: preview-debounce-ms must be a non-negative integer",
            path = config.display()
        )
    );
    assert_eq!(
        session
            .scripts
            .as_ref()
            .unwrap()
            .editor_options()
            .preview_debounce,
        Duration::ZERO
    );
}

fn reload_request(buffer_id: u64) -> zess_protocol::CommandAction {
    zess_protocol::CommandAction::Request {
        target: zess_protocol::CommandTarget::Document { buffer_id },
        request: HostRequest::Action {
            name: "config-reload".into(),
            argument: Value::Null,
        },
    }
}

#[test]
fn configuration_reload_publishes_mouse_settings_and_preserves_the_view() {
    use zess_protocol::{CommandAction, CommandOutcome, CommandTarget};

    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "content").unwrap();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        "configure\n  editor\n    mouse #f\n    scroll-lines 5\n",
    )
    .unwrap();
    let mut session = Session::new(fixture.0.clone(), &[path], Some(config.clone())).unwrap();
    let id = session.client_state.focus;
    let mut client = session.snapshot();
    let buffer_id = client.workspace.current.unwrap();
    assert_eq!(client.workspace_root, fixture.0.to_string_lossy());
    assert!(!client.editor_options.mouse);
    assert!(zess_plugin::text_soft_wrap(
        "text",
        Some(&client.text_options)
    ));
    assert_eq!(
        zess_plugin::text_wrap_indicator("text", Some(&client.text_options)),
        Some(zess_plugin::DEFAULT_WRAP_INDICATOR)
    );
    fs::write(
        &config,
        "configure\n  editor\n    mouse #t\n    scroll-lines 5\n  text\n    header-style \"keyword\"\n    soft-wrap #f\n    wrap-indicator \"-> \"\n",
    )
    .unwrap();
    let outcome = session.begin_operation("valid-config", &reload_request(buffer_id));
    assert_eq!(
        outcome,
        Some(CommandOutcome::Message {
            message: "user plugins reloaded".into()
        })
    );
    let updated = session.snapshot();
    zess_protocol::SessionDelta::between(&client, &updated).apply(&mut client);
    assert!(client.editor_options.mouse);
    assert_eq!(client.editor_options.scroll_lines, 5);
    assert_eq!(client.text_options["header-style"], "keyword");
    assert!(!zess_plugin::text_soft_wrap(
        "text",
        Some(&client.text_options)
    ));
    assert_eq!(client.text_options["wrap-indicator"], "-> ");
    assert_eq!(session.client_state.focus, id);
    assert!(updated.status.is_empty());
    fs::write(
        &config,
        "configure\n  editor\n    scroll-lines 6\nconfigure\n  editor\n    mouse 3\n",
    )
    .unwrap();
    let actions = [
        reload_request(buffer_id),
        CommandAction::Invoke {
            document: None,
            target: CommandTarget::Document { buffer_id },
            name: "config-reload".into(),
            argument: Value::Null,
        },
    ];
    let [request, invocation] = actions.map(|action| {
        let outcome = session.begin_operation("invalid-config", &action);
        let failed = session.snapshot();
        assert_eq!(failed.editor_options, client.editor_options);
        assert_eq!(failed.text_options, client.text_options);
        assert_eq!(failed.focused_view, Some(id));
        assert_ne!(failed.status.message, "user plugins reloaded");
        outcome
    });
    assert!(matches!(request, Some(CommandOutcome::Failed { .. })));
    assert_eq!(invocation, request);
}

#[test]
fn reload_hooks_cannot_publish_unvalidated_view_settings() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "config.w",
        r#"configure
  git
    sidebar-side "right"
register-event "reload"
  lambda : argument
    configure
      git
        sidebar-side "invalid"
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    session.command("config-reload").unwrap_err();
    assert_eq!(
        session.binding_catalog().status.view_options["git"]["sidebar-side"],
        "right"
    );
}

#[test]
fn reload_reports_hook_failure_after_installing_the_configuration() {
    use zess_protocol::CommandOutcome;

    let fixture = Fixture::new();
    let config = fixture.write("config.w", "");
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    let buffer_id = session.snapshot().workspace.current.unwrap();
    fs::write(
        &config,
        "configure\n  editor\n    mouse #f\nregister-event \"reload\"\n  lambda : argument\n    error \"hook rejected configuration\"\n",
    )
    .unwrap();
    assert!(matches!(
        session.begin_operation("failed-hook", &reload_request(buffer_id)),
        Some(CommandOutcome::Failed { error }) if error.message.starts_with("reload hook failed after installing the configuration")
            && format!("{error:#}").contains("hook rejected configuration")
    ));
    let state = session.snapshot();
    assert!(!state.editor_options.mouse);
    assert_ne!(state.status.message, "user plugins reloaded");
}
