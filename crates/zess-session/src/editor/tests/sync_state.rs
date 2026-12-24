use super::*;
use zess_protocol::{CommandAction, CommandOutcome, CommandTarget, ViewContent, ViewSelection};

#[test]
fn opening_an_existing_workspace_document_returns_its_buffer() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "note\n");
    let mut session = fixture.session(&[path]);
    let before = session.snapshot();
    let buffer_id = before.views[0].buffer_id;

    let outcome = session.begin_operation(
        "open",
        &CommandAction::OpenDocument {
            path: Some("note.txt".into()),
        },
    );

    assert_eq!(outcome, Some(CommandOutcome::DocumentOpened { buffer_id }));
    let after = session.snapshot();
    assert_eq!(after.buffers, before.buffers);
    assert_eq!(after.client_actions, before.client_actions);
}

#[test]
fn opening_a_workspace_document_leaves_the_host_view_in_place() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let before = session.snapshot();

    let Some(CommandOutcome::DocumentOpened { buffer_id }) =
        session.begin_operation("new", &CommandAction::OpenDocument { path: None })
    else {
        panic!("scratch creation must return the new buffer ID");
    };

    let after = session.snapshot();
    assert_eq!(after.views, before.views);
    assert_eq!(after.focused_view, before.focused_view);
    assert_eq!(after.buffers.len(), before.buffers.len() + 1);
    assert_eq!(session.document(buffer_id).unwrap().text(), "");
    assert!(matches!(
        &after.client_actions[..],
        [zess_protocol::ClientAction { kind: zess_protocol::ClientActionKind::Open { buffer_id: opened }, .. }] if *opened == buffer_id
    ));
}

#[test]
fn discarding_an_unused_scratch_rebinds_the_host_without_activating_a_pane() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let before = session.snapshot();
    let scratch = before.views[0].buffer_id;
    let Some(CommandOutcome::DocumentOpened { buffer_id }) =
        session.begin_operation("new", &CommandAction::OpenDocument { path: None })
    else {
        panic!("expected the replacement scratch buffer");
    };

    assert_eq!(
        session.begin_operation(
            "discard",
            &CommandAction::DiscardScratch {
                buffer_id: scratch,
                replacement: buffer_id
            },
        ),
        Some(CommandOutcome::ScratchDiscarded {
            buffer_id: scratch,
            replacement: buffer_id
        }),
    );
    let after = session.snapshot();
    assert_eq!(after.focused_view, before.focused_view);
    assert_eq!(after.views[0].buffer_id, buffer_id);
    assert_eq!(after.workspace.current, Some(buffer_id));
    assert_eq!(after.workspace.buffers, [buffer_id]);
    assert_eq!(
        after
            .buffers
            .iter()
            .map(|buffer| buffer.id)
            .collect::<Vec<_>>(),
        [buffer_id]
    );
    assert!(matches!(
        &after.client_actions[..],
        [zess_protocol::ClientAction { kind: zess_protocol::ClientActionKind::Open { buffer_id: opened }, .. }] if *opened == buffer_id
    ));
}

#[test]
fn discarding_the_last_scratch_entry_invalidates_the_old_id_in_detached_hosts() {
    use zess_protocol::{document::DocumentChange, resource::ResourceRequest};

    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.select_client("first", None);
    let buffer_id = session.snapshot().views[0].buffer_id;
    session
        .edit_document(
            buffer_id,
            &[DocumentChange {
                start: 0,
                end: 0,
                insert: "draft".into(),
            }],
            None,
        )
        .unwrap();
    session.handle_resource(ResourceRequest::StackDocuments {
        buffers: vec![buffer_id],
    });
    session.detach_resources(None, |_| false);
    session.select_client("second", Some(buffer_id));
    assert_eq!(session.document(buffer_id).unwrap().text(), "draft");
    let Some(CommandOutcome::ScratchDiscarded { replacement, .. }) =
        session.begin_operation("discard", &CommandAction::DiscardDocument { buffer_id })
    else {
        panic!("discarding the last scratch entry should replace its host");
    };
    assert!(session.document(buffer_id).is_none());
    session.select_client("first", None);
    assert_eq!(session.snapshot().views[0].buffer_id, replacement);
    assert_eq!(session.document(replacement).unwrap().text(), "");
}

#[test]
fn scrolled_text_retains_source_positions_syntax_and_selection() {
    let fixture = Fixture::new();
    let path = fixture.write(
        "source.w",
        &format!(
            "\tdefine 文 a\u{301}🙂 \"hello\" ; {}\n",
            "comment".repeat(16)
        ),
    );
    let config_dir = Fixture::new();
    let config = config_dir.write("config.w", "configure\n  text\n    soft-wrap #f\n");
    let mut session = Session::new(fixture.0.clone(), &[path], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    session.resize(45, 8);
    session.snapshot();
    for key in ["v", "l"] {
        session.input(key);
    }
    let view = session.client_state.focus;
    let buffer = session.client_state.views[&view].location.buffer;
    session
        .buffers
        .get_mut(&buffer)
        .and_then(Buffer::text)
        .unwrap()
        .scroll_view(view, 4, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    let view = loop {
        session.tick();
        let view = session
            .snapshot()
            .views
            .into_iter()
            .find(|snapshot| snapshot.view_id == view)
            .unwrap();
        if matches!(&view.content, ViewContent::Text { lines } if !lines[0].highlights.is_empty()) {
            break view;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    };
    assert!(matches!(view.selection, ViewSelection::Text { ref ranges, .. } if !ranges.is_empty()));
    assert_eq!(view.horizontal_scroll, 4);
    let ViewContent::Text { lines } = &view.content else {
        panic!("expected source text")
    };
    let line = &lines[0];
    assert!(line.text.contains("文 a\u{301}🙂"));
    assert!(line.first_char > 0);
    assert!(
        line.highlights
            .iter()
            .any(|range| range.style == "keyword" && range.start >= line.first_char)
    );
}

#[test]
fn search_prompts_keep_the_cached_document_as_the_render_source() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "source text\n");
    let mut session = fixture.session(&[path]);
    session.input("/");
    let state = session.snapshot();
    assert!(state.prompt.is_some());
    let ViewContent::Text { lines } = &state.views[0].content else {
        panic!("expected document")
    };
    assert!(lines.iter().any(|line| line.text.contains("source text")));
}

#[test]
fn cached_file_browser_renders_item_cells_and_wrapped_preview_text() {
    let fixture = Fixture::new();
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&fixture.0)
            .status()
            .unwrap()
            .success()
    );
    fixture.write("note.w", &"define 界a\u{301}🙂 \"hello\" ".repeat(30));
    assert!(
        std::process::Command::new("git")
            .args(["add", "note.w"])
            .current_dir(&fixture.0)
            .status()
            .unwrap()
            .success()
    );
    let mut session = fixture.session(&[]);
    session.resize(100, 12);
    session.command("files").unwrap();
    settle(&mut session);
    session
        .dispatch(
            session.client_state.focus,
            "navigate",
            json!({"path":"note.w"}),
        )
        .unwrap();
    settle(&mut session);
    session.snapshot();
    session.input("J");
    let state = session.snapshot();
    let surface = &state.surfaces[0];
    assert!(surface.scroll > 0);
    assert!(matches!(&surface.content, ViewContent::Text { lines } if !lines.is_empty()));
    assert!(state.views.iter().any(|view| matches!(&view.content, ViewContent::Items { rows } if rows.iter().any(|row| !row.cells.is_empty()))));
}

#[test]
fn scrolled_diffs_retain_the_source_line_and_its_number() {
    let fixture = Fixture::new();
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&fixture.0)
            .status()
            .unwrap()
            .success()
    );
    fixture.write("note.txt", "original\n");
    assert!(
        std::process::Command::new("git")
            .args(["add", "note.txt"])
            .current_dir(&fixture.0)
            .status()
            .unwrap()
            .success()
    );
    fixture.write("note.txt", &format!("{}界\n", "changed ".repeat(100)));
    let mut session = fixture.session(&[]);
    session.resize(100, 12);
    session.command("git").unwrap();
    settle(&mut session);
    session.focus_preview(session.client_state.focus).unwrap();
    session.snapshot();
    session
        .execute_command("preview.move-right", &json!({}))
        .unwrap();
    let state = session.snapshot();
    let view = state
        .views
        .iter()
        .find(|view| view.kind == "diff" && view.horizontal_scroll > 0)
        .unwrap();
    let ViewContent::Items { rows } = &view.content else {
        panic!("expected diff rows")
    };
    let expected = format!("+{}界", "changed ".repeat(100));
    assert!(
        rows.iter()
            .any(|row| row.text == expected && row.line_number == Some(1))
    );
}

#[test]
fn pasted_text_stays_in_insert_mode_and_undoes_as_one_edit() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "original");
    let mut session = fixture.session(&[path]);
    session.input("i");
    let view = session.client_state.focus;
    let buffer = session.client_state.views[&view].location.buffer;
    let text = session
        .buffers
        .get_mut(&buffer)
        .and_then(Buffer::text)
        .unwrap();
    text.paste_text(view, "界\ntext").unwrap();
    assert_eq!(text.text(), "界\ntextoriginal");
    assert_eq!(text.view(view).mode(), "insert");
    session.execute_command("undo", &json!({})).unwrap();
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .unwrap()
            .text(),
        "original"
    );
}

#[test]
fn clipboard_paste_operations_finish_only_after_the_read_reply() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let view_id = session.client_state.focus;
    let buffer_id = session.client_state.views[&view_id].location.buffer;
    let target = CommandTarget::View { view_id, buffer_id };
    let paste = CommandAction::Invoke {
        target: target.clone(),
        name: "paste-after".into(),
        argument: json!({}),
    };
    for key in ["\"", "+"] {
        session.input(key);
    }
    assert_eq!(session.begin_operation("paste", &paste), None);
    let (id, primary) = session.clipboard_request().unwrap();
    assert!(!primary);
    session.complete_clipboard_read(id, Some("clipboard".into()), None);
    assert_eq!(
        session.take_operation_completions(),
        vec![("paste".into(), CommandOutcome::Applied)]
    );
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer_id)
            .and_then(Buffer::text)
            .unwrap()
            .text(),
        "clipboard"
    );
    for key in ["\"", "+"] {
        session.input(key);
    }
    assert_eq!(session.begin_operation("failed-paste", &paste), None);
    let (id, _) = session.clipboard_request().unwrap();
    let read_error = zess_error::ErrorReport {
        message: "read clipboard device".into(),
        source: Some(Box::new(zess_error::ErrorReport::message("unavailable"))),
    };
    session.complete_clipboard_read(id, None, Some(read_error.clone()));
    assert_eq!(
        session.take_operation_completions(),
        vec![(
            "failed-paste".into(),
            CommandOutcome::Failed {
                error: zess_error::ErrorReport {
                    message: "paste from clipboard".into(),
                    source: Some(Box::new(read_error)),
                }
            }
        )]
    );
    for key in ["\"", "+"] {
        session.input(key);
    }
    assert_eq!(session.begin_operation("cancelled-paste", &paste), None);
    assert_eq!(
        session.begin_operation(
            "move",
            &CommandAction::Invoke {
                target,
                name: "move-left".into(),
                argument: json!({})
            }
        ),
        Some(CommandOutcome::Applied)
    );
    assert!(
        matches!(session.take_operation_completions().as_slice(), [(operation_id, CommandOutcome::Failed {..})] if operation_id == "cancelled-paste")
    );
}

#[test]
fn cancelled_clipboard_reads_cannot_change_text_after_late_replies() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "original");
    let mut session = fixture.session(&[path]);
    let view_id = session.client_state.focus;
    let buffer = session.client_state.views[&view_id].location.buffer;
    for key in ["\"", "+"] {
        session.input(key);
    }
    assert_eq!(
        session.begin_operation(
            "paste",
            &CommandAction::Invoke {
                target: CommandTarget::View {
                    view_id,
                    buffer_id: buffer
                },
                name: "paste-after".into(),
                argument: json!({})
            }
        ),
        None
    );
    let (read_id, _) = session.clipboard_request().unwrap();

    session.cancel_clipboard_operations("attached client changed");
    assert!(session.clipboard_request().is_none());
    let mut completed = session.take_operation_completions();
    completed.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        completed,
        vec![(
            "paste".into(),
            CommandOutcome::Failed {
                error: zess_error::ErrorReport::message("attached client changed")
            }
        ),]
    );
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .unwrap()
            .text(),
        "original"
    );
    assert!(!session.modified());

    session.complete_clipboard_read(read_id, Some("late reply".into()), None);
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .unwrap()
            .text(),
        "original"
    );
    assert_eq!(
        session.take_operation_completions(),
        [] as [(std::string::String, zess_protocol::CommandOutcome); 0]
    );
}

#[test]
fn read_only_text_rejects_paste() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "source");
    let mut session = fixture.session(&[path]);
    let view = session.client_state.focus;
    let buffer = session.client_state.views[&view].location.buffer;
    let text = session
        .buffers
        .get_mut(&buffer)
        .and_then(Buffer::text)
        .unwrap();
    text.set_readonly(true);
    let error = text.paste_text(view, "replacement").unwrap_err();
    assert_eq!(error.to_string(), "buffer is read-only");
    assert_eq!(text.text(), "source");
}

#[test]
fn snapshots_keep_text_view_identity_and_selection_after_editing() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "hello\n");
    let mut session = fixture.session(&[path]);
    let before = session.snapshot();
    for key in ["i", "Ω", "Esc", "l"] {
        session.input(key);
    }
    let after = session.snapshot();
    assert_eq!(after.focused_view, before.focused_view);
    assert_eq!(after.views[0].view_id, before.views[0].view_id);
    assert_eq!(after.views[0].buffer_id, before.views[0].buffer_id);
    assert_eq!(after.views[0].mode, "normal");
    let ViewContent::Text { lines } = &after.views[0].content else {
        panic!("expected text")
    };
    assert_eq!(lines[0].line, 0);
    assert_eq!(lines[0].first_char, 0);
    assert_eq!(lines[0].text.trim_end_matches('\n'), "Ωhello");
    assert!(
        matches!(&after.views[0].selection, ViewSelection::Text { ranges, primary: 0 } if ranges.len() == 1 && ranges[0].anchor == 1 && ranges[0].head == 2)
    );
    assert!(after.modified);
}

#[test]
fn snapshots_do_not_transfer_hidden_parts_of_long_text_lines() {
    let fixture = Fixture::new();
    let path = fixture.write(
        "large.txt",
        &"x".repeat(zess_protocol::MAX_MESSAGE_BYTES + 1),
    );
    let mut session = fixture.session(&[path]);
    session.resize(20, 6);
    let snapshot = session.snapshot();
    let ViewContent::Text { lines } = &snapshot.views[0].content else {
        panic!("expected text")
    };
    assert_eq!(lines[0].first_char, 0);
    assert_ne!(lines[0].text, "");
    assert!(lines[0].text.len() <= 20);
    assert!(serde_json::to_vec(&snapshot).unwrap().len() <= zess_protocol::MAX_MESSAGE_BYTES);
}

#[test]
fn saving_rejects_a_stale_buffer_version() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "old");
    let mut session = fixture.session(std::slice::from_ref(&path));
    let buffer_id = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    let version = match &session.buffers[&buffer_id] {
        Buffer::Text(text) => text.document_version(),
        _ => unreachable!(),
    };
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    let error = session.save_document(buffer_id, version, None).unwrap_err();
    assert_eq!(
        error.to_string(),
        "buffer version changed; refresh before saving"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "old");
    let version = match &session.buffers[&buffer_id] {
        Buffer::Text(text) => text.document_version(),
        _ => unreachable!(),
    };
    let saved = session.save_document(buffer_id, version, None).unwrap();
    assert!(saved > version);
    assert_eq!(fs::read_to_string(path).unwrap(), "!old");
}

#[test]
fn saving_as_rejects_a_path_owned_by_another_workspace_buffer() {
    let fixture = Fixture::new();
    let source = fixture.write("source.txt", "source");
    let destination = fixture.0.join("destination.txt");
    fs::create_dir(fixture.0.join("sub")).unwrap();
    let mut session = fixture.session(std::slice::from_ref(&source));
    let buffer_id = session.snapshot().views[0].buffer_id;
    let Some(CommandOutcome::DocumentOpened {
        buffer_id: destination_buffer,
    }) = session.begin_operation(
        "open-destination",
        &CommandAction::OpenDocument {
            path: Some("sub/../destination.txt".into()),
        },
    )
    else {
        panic!("the prospective destination must have an open buffer");
    };
    assert_ne!(buffer_id, destination_buffer);
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    let source_before = session.document_snapshot(buffer_id).unwrap();
    let destination_before = session.document_snapshot(destination_buffer).unwrap();

    let error = session.command("w destination.txt").unwrap_err();
    assert!(error.to_string().contains("already open"));
    assert!(matches!(
        session.begin_operation(
            "save-as",
            &CommandAction::Request {
                target: zess_protocol::CommandTarget::Document { buffer_id },
                request: HostRequest::Action {
                    name: "write".into(),
                    argument: json!({"argument": "sub/../destination.txt"}),
                },
            },
        ),
        Some(CommandOutcome::Failed { error: zess_error::ErrorReport { message, .. } }) if message.contains("already open")
    ));

    assert_eq!(session.document_snapshot(buffer_id).unwrap(), source_before);
    assert_eq!(
        session.document_snapshot(destination_buffer).unwrap(),
        destination_before
    );
    assert_eq!(fs::read_to_string(source).unwrap(), "source");
    assert!(!destination.exists());
}

#[test]
fn workspace_changes_are_retained_after_client_confirmation() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let original = session.client_state.client_workspace.current.unwrap();
    session.command("new").unwrap();
    let current = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    assert_eq!(session.client_state.client_workspace.buffers, [original]);
    let actions = session
        .client_state
        .client_actions
        .iter()
        .map(|action| action.id)
        .collect::<Vec<_>>();
    for id in actions {
        assert_eq!(
            session.begin_operation(
                "workspace",
                &CommandAction::AcknowledgeClientAction { action_id: id }
            ),
            Some(CommandOutcome::Applied)
        );
    }
    assert_eq!(session.client_state.client_workspace.buffers, [current]);
    assert_eq!(session.client_state.client_workspace.current, Some(current));
}

#[test]
fn a_background_data_action_changes_its_origin_selection() {
    let fixture = Fixture::new();
    fixture.write("a.txt", "a");
    fixture.write("b.txt", "b");
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let origin = session.client_state.focus;
    assert_eq!(selected_row(&session, origin).id, "a.txt");
    session.command("vsplit").unwrap();
    let focus = session.client_state.focus;
    session
        .request(
            origin,
            HostRequest::Action {
                name: "data.move-down".into(),
                argument: Value::Null,
            },
        )
        .unwrap();
    assert_eq!(session.client_state.focus, focus);
    assert_eq!(selected_row(&session, origin).id, "b.txt");
    assert_eq!(selected_row(&session, focus).id, "a.txt");
}

#[test]
fn a_background_navigation_close_preserves_the_focused_help() {
    let fixture = Fixture::new();
    fixture.write("note.txt", "abcd");
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    let origin = session.client_state.focus;
    session.command("vsplit").unwrap();
    session.command("help").unwrap();
    let help = session.client_state.focus;
    assert!(session.client_state.help.is_some());
    session
        .request(
            origin,
            HostRequest::Action {
                name: "quit".into(),
                argument: Value::Null,
            },
        )
        .unwrap();
    assert_eq!(session.client_state.focus, help);
    assert!(session.client_state.help.is_some());
    assert!(matches!(
        session.buffers[&session.client_state.views[&origin].location.buffer],
        Buffer::Text(_)
    ));
}

#[test]
fn a_background_text_action_edits_its_origin_buffer() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "abcd");
    let mut session = fixture.session(&[path]);
    let origin = session.client_state.focus;
    let buffer = session.client_state.views[&origin].location.buffer;
    session.command("vsplit").unwrap();
    session.command("new").unwrap();
    let focus = session.client_state.focus;
    session
        .request(
            origin,
            HostRequest::Action {
                name: "delete-without-yank".into(),
                argument: Value::Null,
            },
        )
        .unwrap();
    assert_eq!(session.client_state.focus, focus);
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .unwrap()
            .text()
            .unwrap()
            .text(),
        "bcd"
    );
}

#[test]
fn a_background_new_command_replaces_its_origin_view() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "abcd");
    let mut session = fixture.session(&[path]);
    let origin = session.client_state.focus;
    let buffer = session.client_state.views[&origin].location.buffer;
    session.command("vsplit").unwrap();
    let focus = session.client_state.focus;
    session
        .request(
            origin,
            HostRequest::Action {
                name: "new".into(),
                argument: Value::Null,
            },
        )
        .unwrap();
    assert_eq!(session.client_state.focus, focus);
    assert_eq!(session.client_state.views[&focus].location.buffer, buffer);
    assert_ne!(session.client_state.views[&origin].location.buffer, buffer);
}

#[test]
fn a_background_plugin_open_uses_its_origin_view() {
    let fixture = Fixture::new();
    fixture.write("note.txt", "abcd");
    let mut session = fixture.session(&[]);
    let origin = session.client_state.focus;
    session.command("vsplit").unwrap();
    let focus = session.client_state.focus;
    let buffer = session.client_state.views[&focus].location.buffer;
    session
        .request(
            origin,
            HostRequest::OpenBuffer {
                focus: false,
                kind: "files".into(),
                argument: Value::Null,
            },
        )
        .unwrap();
    assert_eq!(session.client_state.focus, focus);
    assert_eq!(session.client_state.views[&focus].location.buffer, buffer);
    assert!(
        matches!(&session.buffers[&session.client_state.views[&origin].location.buffer], Buffer::Data { kind, .. } if kind == "files")
    );
}

#[test]
fn a_background_write_saves_its_origin_buffer() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "abcd");
    let mut session = fixture.session(std::slice::from_ref(&path));
    let origin = session.client_state.focus;
    session.input("i");
    session.input("x");
    session.input("Esc");
    session.command("vsplit").unwrap();
    session.command("new").unwrap();
    let focus = session.client_state.focus;
    session
        .request(
            origin,
            HostRequest::Action {
                name: "write".into(),
                argument: Value::Null,
            },
        )
        .unwrap();
    assert_eq!(session.client_state.focus, focus);
    assert_eq!(fs::read_to_string(path).unwrap(), "xabcd");
}

#[test]
fn a_background_quit_targets_its_own_buffer_without_changing_focus() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    for key in ["i", "x", "Esc"] {
        session.input(key);
    }
    let origin = session.client_state.focus;
    let buffer = session.client_state.views[&origin].location.buffer;
    session.command("vsplit").unwrap();
    session.command("new").unwrap();
    let focus = session.client_state.focus;
    session
        .request(
            origin,
            HostRequest::Action {
                name: "quit".into(),
                argument: Value::Null,
            },
        )
        .unwrap();
    assert_eq!(session.client_state.focus, focus);
    assert!(session.client_state.client_actions.iter().any(|action| matches!(action.kind, zess_protocol::ClientActionKind::Close { buffer_id, force: false } if buffer_id == buffer)));
}

#[test]
fn closing_a_modified_buffer_requires_force() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.input("i");
    session.input("x");
    session.input("Esc");
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    session.command("q").unwrap();
    let action = session
        .client_state
        .client_actions
        .iter()
        .find(|action| matches!(action.kind, zess_protocol::ClientActionKind::Close { .. }))
        .unwrap()
        .id;
    assert!(
        session
            .close_client_buffer(action, buffer, None, false)
            .is_err()
    );
    assert!(session.modified());
    session.command("q!").unwrap();
    let action = session
        .client_state
        .client_actions
        .iter()
        .find(|action| matches!(action.kind, zess_protocol::ClientActionKind::Close { .. }))
        .unwrap()
        .id;
    session
        .close_client_buffer(action, buffer, None, true)
        .unwrap();
    assert!(!session.modified());
    assert!(!session.buffers.contains_key(&buffer));
}

#[test]
fn discarding_a_diff_document_preserves_another_clients_covered_layer() {
    use zess_protocol::document::DocumentChange;
    use zess_protocol::resource::ResourceRequest;

    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "note");
    let mut session = fixture.session(&[]);
    session.select_client("first", None);
    session.select_client("second", None);
    let buffer_id = session.load_file(&path).unwrap();
    session
        .edit_document(
            buffer_id,
            &[DocumentChange {
                start: 0,
                end: 0,
                insert: "shared ".into(),
            }],
            None,
        )
        .unwrap();
    session.handle_resource(ResourceRequest::StackDocuments {
        buffers: vec![
            buffer_id,
            session.client_state.client_workspace.current.unwrap(),
        ],
    });

    let discard = CommandAction::DiscardDocument { buffer_id };
    session.select_client("first", None);
    assert_eq!(
        session.begin_operation("discard-first", &discard),
        Some(CommandOutcome::Applied)
    );
    session.select_client("second", None);
    assert_eq!(session.document(buffer_id).unwrap().text(), "shared note");
    assert!(session.document(buffer_id).unwrap().modified());

    let version = session.document(buffer_id).unwrap().document_version();
    fs::write(&path, "updated on disk").unwrap();
    session.handle_resource(ResourceRequest::StackDocuments { buffers: vec![] });
    assert_eq!(
        session.begin_operation("discard-second", &discard),
        Some(CommandOutcome::Applied)
    );
    let reopened = session.document(buffer_id).unwrap();
    assert_eq!(reopened.text(), "updated on disk");
    assert!(!reopened.modified());
    assert!(reopened.document_version() > version);
    assert!(
        session
            .change_document_history(
                buffer_id,
                &zess_protocol::document::DocumentHistoryAction::Undo
            )
            .is_err()
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "updated on disk");
}

#[test]
fn closing_the_last_file_opens_a_scratch_buffer() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "note");
    let mut session = fixture.session(&[path]);
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    session.command("q").unwrap();
    let action = session
        .client_state
        .client_actions
        .iter()
        .find(|action| matches!(action.kind, zess_protocol::ClientActionKind::Close { .. }))
        .unwrap()
        .id;
    session
        .close_client_buffer(action, buffer, None, false)
        .unwrap();
    assert!(!session.buffers.contains_key(&buffer));
    let current = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    assert!(
        matches!(&session.buffers[&current], Buffer::Text(text) if text.path().is_none() && !text.modified())
    );
}

#[test]
fn closing_a_buffer_replaces_it_in_every_split() {
    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "note");
    let mut session = fixture.session(&[path]);
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    session.command("vsplit").unwrap();
    session.command("q").unwrap();
    let action = session
        .client_state
        .client_actions
        .iter()
        .find(|action| matches!(action.kind, zess_protocol::ClientActionKind::Close { .. }))
        .unwrap()
        .id;
    session
        .close_client_buffer(action, buffer, None, false)
        .unwrap();
    assert!(!session.buffers.contains_key(&buffer));
    let replacement = session.client_state.client_workspace.current.unwrap();
    let mut pages = Vec::new();
    session
        .client_state
        .layout
        .as_ref()
        .unwrap()
        .leaves(&mut pages);
    assert_eq!(pages.len(), 2);
    assert!(pages.into_iter().all(|page| {
        session.client_state.views[&session.client_state.views.main(page)]
            .location
            .buffer
            == replacement
    }));
}
