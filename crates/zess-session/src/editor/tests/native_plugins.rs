use super::*;

#[test]
fn a_script_cannot_poll_or_cancel_a_native_job() {
    use zess_services::{FileRead, QueryPoll, QueryRequest, QueryResult};

    let fixture = Fixture::new();
    let path = fixture.write("note.txt", "native contents");
    let config = fixture.write(
        "jobs.scm",
        r#"
(register-event "poll-job" (lambda (handle) (host-call "job.poll" (hash 'handle handle))))
(register-event "cancel-job" (lambda (handle) (host-call "job.cancel" (hash 'handle handle))))
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    let handle = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &Value::Null,
    )["next_handle"]
        .as_u64()
        .unwrap();
    let mut task = session
        .services
        .borrow_mut()
        .start_query(QueryRequest::ReadFile { path })
        .unwrap();
    let runtime = session.scripts.as_mut().unwrap();
    assert_eq!(
        runtime.event("poll-job", &json!(handle)).unwrap()["error"],
        "unknown or completed job handle",
    );
    assert_eq!(
        runtime.event("cancel-job", &json!(handle)).unwrap()["status"],
        "cancelled"
    );

    wait_until(&mut session, |session| {
        let QueryPoll::Ready(result) = session.services.borrow_mut().poll_query(&mut task).unwrap()
        else {
            return false;
        };
        let QueryResult::FileRead {
            file: FileRead::Present { text, .. },
        } = result.unwrap()
        else {
            panic!("the native file job should return its file contents");
        };
        assert_eq!(text, "native contents");
        true
    });
}

#[test]
fn editor_hooks_deliver_typed_and_legacy_requests() {
    use zess_protocol::{
        CommandAction, CommandOutcome,
        editor_events::{EditorEvent, EditorSelection, EventSource},
    };

    let fixture = Fixture::new();
    let file = fixture.write("note.txt", "note\n");
    let config = fixture.write(
        "hooks.w",
        r#"
require "zess/ui"
register-event "input"
  lambda : argument
    request-message "typed input hook"
register-event "selection-changed"
  lambda : argument
    obj 'type "message" 'text "legacy selection hook"
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[file], Some(config)).unwrap();
    session.input_result("h").unwrap();
    assert_eq!(session.client_state.status.to_string(), "typed input hook");
    session.input_result("l").unwrap();
    assert_eq!(
        session.client_state.status.to_string(),
        "legacy selection hook"
    );

    let view_id = session.client_state.focus;
    let source = EventSource::View {
        view_id,
        buffer_id: session.client_state.views[&view_id].location.buffer,
    };
    for (id, event, message) in [
        (
            "typed-input",
            EditorEvent::Input { key: "l".into() },
            "typed input hook",
        ),
        (
            "legacy-selection",
            EditorEvent::SelectionChanged {
                selection: EditorSelection::Text {
                    cursors: Vec::new(),
                },
            },
            "legacy selection hook",
        ),
    ] {
        assert_eq!(
            session.begin_operation(
                id,
                &CommandAction::Observe {
                    source: source.clone(),
                    event
                }
            ),
            Some(CommandOutcome::Message {
                message: message.into()
            }),
        );
    }
}

fn page(session: &mut Session) {
    session.input("C-w");
    session.input("]");
    settle(session);
}

fn preview_text(session: &Session, source: ViewId) -> String {
    let buffer = preview_buffer(session, source);
    match &session.buffers[&buffer] {
        Buffer::PreviewText { text, .. } => text.text(),
        Buffer::PreviewDiff { diff, .. } => diff.raw.clone(),
        _ => panic!("{}", session.client_state.status),
    }
}

fn commit_diff(session: &Session, source: ViewId) -> &str {
    let target = session
        .client_state
        .views
        .page(source)
        .previews
        .as_ref()
        .unwrap()
        .members
        .iter()
        .find(|member| member.id == "main")
        .unwrap()
        .view()
        .unwrap()
        .id;
    let Buffer::PreviewDiff { path, diff } =
        &session.buffers[&session.client_state.views[&target].location.buffer]
    else {
        panic!("expected historical file diff")
    };
    assert_eq!(path, "note.txt");
    &diff.raw
}

#[test]
fn git_help_opens_from_browser_keys_and_restores_the_source_view() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "working\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    git(&fixture, &["commit", "--quiet", "-m", "initial"]);
    fs::write(fixture.0.join("note.txt"), "changed\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    let source = session.client_state.focus;
    for (title, key, description) in [
        ("Git changes", "g f", "Open source file"),
        ("Git history", "Enter", "Browse commit files"),
        ("Git commit files", "g f", "Open historical file"),
    ] {
        for keys in [
            vec!["?"],
            vec!["space", "?"],
            vec![":", "h", "e", "l", "p", "Enter"],
        ] {
            for key in keys {
                session.input(key);
            }
            // Pending browser queries may finish while Help owns the focus.
            settle(&mut session);
            let layout = panes(&session);
            let help = session.client_state.help.as_ref().unwrap().view;
            assert_eq!(session.client_state.focus, help);
            let display = &session.client_state.views[&help].location.display;
            assert_eq!(display.header, "Help: Git", "{title}");
            assert_eq!(
                display.rows.iter().find(|row| row.id == key).unwrap().text,
                format!("{key:<20} {description}")
            );
            for key in ["C-w [", "C-w ]"] {
                assert_eq!(
                    display.rows.iter().find(|row| row.id == key).unwrap().text,
                    format!("{key:<20} Switch Git page")
                );
            }
            session.input("q");
            assert!(session.client_state.help.is_none());
            assert_eq!(session.client_state.focus, source);
            assert_eq!(panes(&session), layout);
        }
        if title == "Git changes" {
            page(&mut session);
        } else if title == "Git history" {
            session.input("Enter");
        }
    }
}

#[test]
fn git_file_layers_stay_open_after_saving_until_explicitly_closed() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    let path = fixture.0.join("note.txt");
    fs::write(&path, "original\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    let layout = panes(&session);
    session.input("e");
    let layer = session.client_state.focus;
    let buffer = session.client_state.views[&layer].location.buffer;
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    session.command("write").unwrap();
    settle(&mut session);
    assert_eq!(fs::read_to_string(&path).unwrap(), "!original\n");
    assert_eq!(session.client_state.focus, layer);
    assert_eq!(session.client_state.views[&layer].location.buffer, buffer);
    assert_eq!(session.client_state.views.child(source), Some(layer));
    assert_eq!(panes(&session), layout);
    for key in ["i", "?", "Esc"] {
        session.input(key);
    }
    session.command("write-quit").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "?!original\n");
    assert_eq!(session.client_state.focus, source);
    assert!(!session.client_state.views.contains_key(&layer));
    assert!(!session.buffers.contains_key(&buffer));
    assert_eq!(panes(&session), layout);
}

#[cfg(unix)]
fn files_save_fixture() -> Fixture {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("dir")).unwrap();
    fs::create_dir_all(fixture.0.join("other/dir")).unwrap();
    std::os::unix::fs::symlink(&fixture.0, fixture.0.join("alias")).unwrap();
    fixture
}

#[cfg(unix)]
fn redirect_files_save_alias(fixture: &Fixture) {
    assert_eq!(fs::read(fixture.0.join("dir/first")).unwrap(), b"");
    let alias = fixture.0.join("alias");
    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(fixture.0.join("other"), alias).unwrap();
}

#[test]
fn files_report_malformed_prompt_results_without_changing_the_plan() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let view = session.client_state.focus;

    for (result, invalid) in [
        (
            json!({"purpose": "other", "text": "new.txt", "cancelled": false}),
            false,
        ),
        (json!({"text": "new.txt", "cancelled": false}), true),
        (json!({"purpose": "create", "cancelled": false}), true),
        (
            json!({"purpose": "create", "text": "new.txt", "cancelled": "false"}),
            true,
        ),
        (
            json!({"purpose": "create", "text": "new.txt", "cancelled": true}),
            false,
        ),
    ] {
        let outcome = session.dispatch(view, "layer_result", result.clone());
        assert_eq!(outcome.is_err(), invalid, "{result}: {outcome:?}");
        assert!(!session.modified(), "{result}");
    }
}

#[cfg(unix)]
fn subscribe_files_page(
    session: &mut Session,
    page_id: zess_protocol::resource::PageId,
    clone_from: Option<zess_protocol::resource::PageSplit>,
) -> zess_protocol::resource::PageCommandInput {
    use zess_protocol::resource::{PageCommandInput, PageInput, PageSource, ResourceRequest};

    let input = PageCommandInput {
        generation: 1,
        selection: zess_plugin::ItemSelection::default(),
        item_source_revision: None,
        register: None,
    };
    session.handle_resource(ResourceRequest::Subscribe {
        subscription_id: page_id.sequence,
        page_id,
        clone_from,
        source: PageSource {
            kind: "files".into(),
            argument: Value::Null,
        },
        input: PageInput {
            generation: input.generation,
            selection: input.selection.clone(),
            register: None,
            mode: "normal".into(),
            filter: None,
            source_buffer: None,
            width: 40,
            active: true,
            preview_width: 40,
            preview_height: 22,
        },
    });
    input
}

#[cfg(unix)]
fn stage_files_page_save(session: &mut Session, input: &zess_protocol::resource::PageCommandInput) {
    use zess_protocol::{CommandAction, CommandOutcome};

    for (completion, path) in [("first", "dir/first"), ("second", "alias/dir/first")] {
        assert_eq!(
            session.begin_operation(
                completion,
                &CommandAction::PagePrompt {
                    subscription_id: 1,
                    input: input.clone(),
                    purpose: "create".into(),
                    confirmation: None,
                    text: path.into(),
                    cancelled: false,
                },
            ),
            Some(CommandOutcome::Applied)
        );
    }
    session.take_resource_updates();
}

#[cfg(unix)]
#[test]
fn inactive_files_view_can_retry_a_partial_save_after_the_original_view_closes() {
    use zess_protocol::resource::{PageId, PageSplit, ResourceRequest};
    use zess_protocol::{CommandAction, CommandOutcome};

    let fixture = files_save_fixture();
    let mut session = fixture.session(&[]);
    let model = PageId {
        context_epoch: 0,
        sequence: 1,
    };
    let input = subscribe_files_page(&mut session, model, None);
    stage_files_page_save(&mut session, &input);
    let clone = PageId {
        sequence: 2,
        ..model
    };
    subscribe_files_page(
        &mut session,
        clone,
        Some(PageSplit {
            source: model,
            model,
        }),
    );
    session.handle_resource(ResourceRequest::Release {
        subscription_id: clone.sequence,
    });
    session.handle_resource(ResourceRequest::Discard { page_id: model });
    assert!(session.modified());

    let save = CommandAction::SavePage { model };
    assert!(matches!(
        session.begin_operation("save", &save),
        Some(CommandOutcome::Failed { .. })
    ));
    assert!(session.modified());
    assert!(session.take_resource_updates().is_empty());

    redirect_files_save_alias(&fixture);
    assert_eq!(
        session.begin_operation("retry", &save),
        Some(CommandOutcome::Applied)
    );
    assert!(!session.modified());
    assert_eq!(fs::read(fixture.0.join("alias/dir/first")).unwrap(), b"");
}

#[cfg(unix)]
#[test]
fn an_unsubscribed_files_clone_retains_its_clients_model_until_discarded() {
    use zess_protocol::resource::{PageId, PageSource, PageSplit, ResourceRequest};
    use zess_protocol::workspace_view::{Layer, LayerContent, PagePosition, WorkspaceView};

    let fixture = files_save_fixture();
    let mut session = fixture.session(&[]);
    session.select_client("first", None);
    let model = PageId {
        context_epoch: 0,
        sequence: 1,
    };
    let input = subscribe_files_page(&mut session, model, None);
    stage_files_page_save(&mut session, &input);
    let clone = PageId {
        sequence: 2,
        ..model
    };
    let page = PagePosition {
        page_id: clone,
        clone_from: Some(PageSplit {
            source: model,
            model,
        }),
        source: PageSource {
            kind: "files".into(),
            argument: Value::Null,
        },
        source_buffer: None,
        selection: input.selection,
        scroll: 0,
        horizontal_scroll: 0,
        mode: "normal".into(),
        filter: None,
        files_expanded: None,
        inactive_tabs: Vec::new(),
        preview: None,
    };
    let mut view = WorkspaceView {
        stacks: [(
            1,
            vec![Layer {
                id: 1,
                content: LayerContent::Page(Box::new(page)),
            }],
        )]
        .into(),
        page_watermarks: vec![clone],
        ..WorkspaceView::default()
    };
    session.detach_resources(Some(&view), |_| false);
    assert!(session.modified());
    session.refresh_modified_page_models(&mut view);
    assert_eq!(view.modified_models, [model].into());

    session.select_client("second", None);
    session.refresh_modified_page_models(&mut view);
    assert!(view.modified_models.is_empty());
    subscribe_files_page(&mut session, model, None);
    session.handle_resource(ResourceRequest::DiscardModel { model });
    assert!(session.modified());

    session.select_client("first", None);
    session.handle_resource(ResourceRequest::DiscardModel { model });
    assert!(!session.modified());
    assert!(!fixture.0.join("dir/first").exists());
}

#[cfg(unix)]
#[test]
fn files_save_reports_partial_failure_and_retries_pending_page_operations() {
    use zess_protocol::resource::PageId;
    use zess_protocol::{CommandAction, CommandOutcome, CommandTarget};

    for name in ["write", "write-quit"] {
        let fixture = files_save_fixture();
        let mut session = fixture.session(&[]);
        let page_id = PageId {
            context_epoch: 0,
            sequence: 1,
        };
        let input = subscribe_files_page(&mut session, page_id, None);
        stage_files_page_save(&mut session, &input);
        let save = CommandAction::Invoke {
            target: CommandTarget::Page {
                subscription_id: 1,
                input,
            },
            name: name.into(),
            argument: Value::Null,
        };
        let outcome = session.begin_operation("save", &save);
        let Some(CommandOutcome::Failed { error }) = outcome else {
            panic!("{name}: expected filesystem error, got {outcome:?}");
        };
        assert!(error.source.is_some(), "{name}: {error:#}");
        let wire_outcome = serde_json::to_value(CommandOutcome::Failed { error }).unwrap();
        assert!(wire_outcome.get("source").is_some_and(Value::is_object));
        assert_eq!(fs::read(fixture.0.join("dir/first")).unwrap(), b"");
        let updates = session.take_resource_updates();
        let [update] = updates.as_slice() else {
            panic!("expected one update for the partially saved page");
        };
        assert_eq!(update.output.modified, Some(true));
        let display = update.output.display.as_ref().unwrap();
        assert_eq!(display.status_data["files"]["pending_count"], 1);
        let files = update.output.workspace_files.as_ref().unwrap();
        let [(path, zess_plugin::FileEdit::Create { directory: false })] = files.pending.as_slice()
        else {
            panic!("only the failed create should remain pending");
        };
        assert_eq!(path, "alias/dir/first");
        assert!(!update.output.requests.iter().any(|request| {
            matches!(
                request,
                HostRequest::Close
                    | HostRequest::Navigate {
                        navigation: zess_plugin::Navigation::Back,
                    }
            )
        }));

        redirect_files_save_alias(&fixture);
        assert!(!fixture.0.join("alias/dir/first").exists());
        let outcome = session.begin_operation("retry", &save);
        if name == "write-quit" {
            assert!(matches!(
                outcome,
                Some(CommandOutcome::PageApplied { page_id: page, navigation, .. })
                    if page == page_id && navigation == [zess_plugin::Navigation::Back]
            ));
        } else {
            assert_eq!(outcome, Some(CommandOutcome::Applied));
        }
        assert!(
            session
                .take_resource_updates()
                .iter()
                .any(|update| { update.output.modified == Some(false) })
        );
        assert_eq!(fs::read(fixture.0.join("dir/first")).unwrap(), b"");
        assert_eq!(fs::read(fixture.0.join("alias/dir/first")).unwrap(), b"");
    }
}

#[cfg(unix)]
fn stage_legacy_files_save(fixture: &Fixture) -> Session {
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    for path in ["dir/first", "alias/dir/first"] {
        session.command("files.create").unwrap();
        session
            .execute_command("prompt.clear", &Value::Null)
            .unwrap();
        session
            .execute_command("prompt.insert-text", &json!({"text": path}))
            .unwrap();
        session
            .execute_command("prompt.submit", &Value::Null)
            .unwrap();
    }
    session
}

#[cfg(unix)]
#[test]
fn view_targeted_files_save_reports_the_filesystem_error_and_preserves_pending_operations() {
    use zess_protocol::{CommandAction, CommandOutcome, CommandTarget};

    for command in ["write", "write-quit"] {
        let fixture = files_save_fixture();
        let mut session = stage_legacy_files_save(&fixture);
        let view_id = session.client_state.focus;
        let files = session.client_state.views[&view_id].location.buffer;
        let save = CommandAction::Invoke {
            target: CommandTarget::View {
                view_id,
                buffer_id: files,
            },
            name: command.into(),
            argument: Value::Null,
        };
        let outcome = session.begin_operation("save", &save);
        assert!(
            matches!(outcome, Some(CommandOutcome::Failed { error }) if error.source.is_some())
        );
        assert_eq!(
            session.client_state.views[&session.client_state.focus]
                .location
                .buffer,
            files
        );
        assert!(session.modified());

        redirect_files_save_alias(&fixture);
        assert_eq!(
            session.begin_operation("retry", &save),
            Some(CommandOutcome::Message {
                message: "Saved file operations".into(),
            })
        );
        assert_eq!(fs::read(fixture.0.join("alias/dir/first")).unwrap(), b"");
        assert_eq!(
            session.client_state.views[&session.client_state.focus]
                .location
                .buffer
                == files,
            command == "write"
        );
    }
}

#[cfg(unix)]
#[test]
fn direct_files_save_returns_the_filesystem_error_and_preserves_pending_operations() {
    for command in ["w", "wq"] {
        let fixture = files_save_fixture();
        let mut session = stage_legacy_files_save(&fixture);
        let files = session.client_state.views[&session.client_state.focus]
            .location
            .buffer;

        let error = session.command(command).unwrap_err();
        let error = error
            .downcast_ref::<zess_error::SharedError>()
            .and_then(|error| error.as_error().downcast_ref::<std::io::Error>())
            .expect("a Files save conflict should retain its filesystem error");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            session.client_state.views[&session.client_state.focus]
                .location
                .buffer,
            files
        );
        assert!(session.modified());

        redirect_files_save_alias(&fixture);
        session.command(command).unwrap();
        assert_eq!(fs::read(fixture.0.join("alias/dir/first")).unwrap(), b"");
        assert_eq!(
            session.client_state.views[&session.client_state.focus]
                .location
                .buffer
                == files,
            command == "w"
        );
    }
}

#[cfg(unix)]
#[test]
fn files_save_from_command_prompt_shows_the_filesystem_error_and_keeps_the_page_open() {
    let fixture = files_save_fixture();
    let mut session = stage_legacy_files_save(&fixture);
    let files = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;

    for key in [":", "w", "q", "Enter"] {
        session.input(key);
    }
    let [error] = session.client_state.status.errors.as_slice() else {
        panic!("the Files command prompt should report one save error");
    };
    assert!(error.source.is_some(), "{error:#}");
    assert_eq!(fs::read(fixture.0.join("dir/first")).unwrap(), b"");
    assert_eq!(
        session.client_state.views[&session.client_state.focus]
            .location
            .buffer,
        files
    );
    assert!(session.modified());
}

#[test]
fn opening_an_empty_commit_diff_shows_its_own_summary_and_keeps_history_focused() {
    let (fixture, _) = repository();
    git(
        &fixture,
        &["commit", "--allow-empty", "--quiet", "-m", "empty"],
    );
    let empty = git(&fixture, &["rev-parse", "HEAD"]);
    git(&fixture, &["commit", "--quiet", "-am", "newest"]);
    let mut session = fixture.session(&[]);
    open_history(&mut session);
    let history = session.client_state.focus;

    for key in ["j", "space", "g", "d"] {
        session.input(key);
    }
    settle(&mut session);
    assert_eq!(session.client_state.focus, history);
    let Buffer::PreviewRows { path, display, .. } =
        &session.buffers[&preview_buffer(&session, history)]
    else {
        panic!("an empty commit should still have a summary");
    };
    assert_eq!(path, &empty);
    assert!(!display.loading);

    for key in ["j", "space", "g", "d"] {
        session.input(key);
    }
    settle(&mut session);
    assert_ne!(session.client_state.focus, history);
    let expected = git(
        &fixture,
        &[
            "show",
            "--no-ext-diff",
            "--no-textconv",
            "--format=",
            "HEAD~2",
        ],
    );
    assert_eq!(preview_text(&session, history), format!("{expected}\n"));
}

#[test]
fn history_yanks_the_full_id_and_opens_every_file_in_the_selected_commit() {
    let (fixture, path) = repository();
    fixture.write("added.txt", "second file\n");
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "two changes"]);
    let selected = git(&fixture, &["rev-parse", "HEAD"]);
    fs::write(&path, "latest\n").unwrap();
    git(&fixture, &["commit", "--quiet", "-am", "newest"]);
    fs::write(&path, "uncommitted\n").unwrap();

    let mut session = fixture.session(&[]);
    open_history(&mut session);
    let history = session.client_state.focus;
    for key in ["j", "space", "g", "y", "space", "g", "d"] {
        session.input(key);
    }
    settle(&mut session);

    let mut clipboard = Vec::new();
    session.flush_clipboard_writes(|text| {
        clipboard.push(text);
        Ok(())
    });
    assert_eq!(clipboard, [selected.clone()]);
    assert_ne!(session.client_state.focus, history);
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    let Buffer::PreviewDiff { diff, .. } = &session.buffers[&buffer] else {
        panic!("the commit command should focus a native diff");
    };
    let expected = git(
        &fixture,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            &format!("{selected}^"),
            &selected,
        ],
    );
    assert_eq!(diff.raw, format!("{expected}\n"));
    assert_eq!(
        diff.source,
        Some(zess_git::DiffSource::Commit {
            commit: selected.clone()
        })
    );
    assert!(session.command_candidates("git.diff.stage-hunk").is_empty());

    session
        .execute_command("preview.return", &json!({}))
        .unwrap();
    assert_eq!(session.client_state.focus, history);
    assert_eq!(
        session.client_state.views[&history]
            .location
            .selection
            .primary
            .as_ref(),
        Some(&selected)
    );
}

#[test]
fn changes_show_only_the_diff_sides_present_in_the_selected_file() {
    for (staged, unstaged, expected) in [
        (false, true, vec!["unstaged"]),
        (true, false, vec!["staged"]),
        (true, true, vec!["unstaged", "staged"]),
    ] {
        let fixture = Fixture::new();
        git(&fixture, &["init", "--quiet"]);
        let path = fixture.0.join("note.txt");
        fs::write(&path, "baseline\n").unwrap();
        git(&fixture, &["add", "note.txt"]);
        git(&fixture, &["commit", "--quiet", "-m", "baseline"]);
        if staged {
            fs::write(&path, "staged\n").unwrap();
            git(&fixture, &["add", "note.txt"]);
        }
        if unstaged {
            fs::write(&path, "worktree\n").unwrap();
        }
        let mut session = fixture.session(&[]);
        session.command("git").unwrap();
        settle(&mut session);
        let source = session.client_state.focus;
        let members = &session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .unwrap()
            .members;
        assert_eq!(
            members
                .iter()
                .map(|member| member.id.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(panes(&session).len(), expected.len() + 1);
        for member in members {
            let Buffer::PreviewDiff { diff, .. } = &session.buffers[&session.client_state.views
                [&member.view().unwrap().id]
                .location
                .buffer]
            else {
                panic!("expected a diff preview")
            };
            let expected = if member.id == "staged" {
                git(
                    &fixture,
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--cached",
                        "--",
                        "note.txt",
                    ],
                )
            } else {
                git(
                    &fixture,
                    &["diff", "--no-ext-diff", "--no-textconv", "--", "note.txt"],
                )
            };
            assert_eq!(diff.raw, format!("{expected}\n"));
        }
        let target = members[0].view().unwrap().id;
        session.input("Enter");
        assert_eq!(session.client_state.focus, target);
        input_command(&mut session, "q");
        assert_eq!(session.client_state.focus, source);
    }
}

#[test]
fn removing_the_focused_diff_returns_focus_to_changes() {
    for removed in ["staged", "unstaged"] {
        let fixture = Fixture::new();
        git(&fixture, &["init", "--quiet"]);
        let path = fixture.0.join("note.txt");
        fs::write(&path, "baseline\n").unwrap();
        git(&fixture, &["add", "note.txt"]);
        git(&fixture, &["commit", "--quiet", "-m", "baseline"]);
        fs::write(&path, "staged\n").unwrap();
        git(&fixture, &["add", "note.txt"]);
        fs::write(&path, "worktree\n").unwrap();
        let mut session = fixture.session(&[]);
        session.command("git").unwrap();
        settle(&mut session);
        let source = session.client_state.focus;
        let members = &session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .unwrap()
            .members;
        let discarded = members
            .iter()
            .find(|member| member.id == removed)
            .unwrap()
            .view()
            .unwrap()
            .id;
        let retained = members
            .iter()
            .find(|member| member.id != removed)
            .unwrap()
            .view()
            .unwrap()
            .id;
        let discarded_buffer = session.client_state.views[&discarded].location.buffer;
        let retained_buffer = session.client_state.views[&retained].location.buffer;
        session.focus_view(discarded).unwrap();
        session.input("/");
        session.input("b");
        assert!(session.client_state.prompt.is_some());
        if removed == "staged" {
            git(&fixture, &["reset", "--quiet", "HEAD", "--", "note.txt"]);
        } else {
            git(&fixture, &["add", "note.txt"]);
        }
        wait_until(&mut session, |session| {
            session
                .client_state
                .views
                .page(source)
                .previews
                .as_ref()
                .unwrap()
                .members
                .len()
                == 1
        });
        settle(&mut session);
        assert_eq!(session.client_state.focus, source);
        assert!(session.client_state.prompt.is_none());
        assert!(!session.client_state.views.contains_key(&discarded));
        assert!(!session.buffers.contains_key(&discarded_buffer));
        assert_eq!(
            session
                .client_state
                .views
                .page(source)
                .previews
                .as_ref()
                .unwrap()
                .members[0]
                .view()
                .unwrap()
                .id,
            retained
        );
        assert_eq!(
            session.client_state.views[&retained].location.buffer,
            retained_buffer
        );
        assert_eq!(panes(&session).len(), 2);
        let stats = session.services.borrow_mut().call_script(
            &mut zess_services::ScriptJobs::default(),
            "service.stats",
            &json!({}),
        );
        assert_eq!(stats["observed_queries"], 2);
        session.input("Enter");
        assert_eq!(session.client_state.focus, retained);
        input_command(&mut session, "q");
        assert_eq!(session.client_state.focus, source);
    }
}

#[test]
fn staged_and_unstaged_diffs_are_visible_together_and_keep_the_focused_pane() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    let path = fixture.0.join("note.txt");
    fs::write(&path, "baseline\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    git(&fixture, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(&path, "staged\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    fs::write(&path, "worktree\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    assert_eq!(
        session.client_state.views[&source]
            .location
            .display
            .rows
            .len(),
        1
    );
    let group = &session
        .client_state
        .views
        .page(source)
        .previews
        .as_ref()
        .unwrap();
    assert_eq!(group.members.len(), 2);
    let unstaged = group
        .members
        .iter()
        .find(|member| member.id == "unstaged")
        .unwrap()
        .view()
        .unwrap()
        .id;
    let staged = group
        .members
        .iter()
        .find(|member| member.id == "staged")
        .unwrap()
        .view()
        .unwrap()
        .id;
    for (view, args) in [
        (
            unstaged,
            vec!["diff", "--no-ext-diff", "--no-textconv", "--", "note.txt"],
        ),
        (
            staged,
            vec![
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--cached",
                "--",
                "note.txt",
            ],
        ),
    ] {
        let Buffer::PreviewDiff { diff, .. } =
            &session.buffers[&session.client_state.views[&view].location.buffer]
        else {
            panic!("{}", session.client_state.status)
        };
        assert_eq!(diff.raw, format!("{}\n", git(&fixture, &args)));
    }
    session.focus_view(staged).unwrap();
    for (width, columns) in [(241, false), (242, true), (80, false), (300, true)] {
        session.resize(width, 24);
        session.snapshot();
        let layout = panes(&session);
        let (_, ax, ay, aw, ah) = layout
            .iter()
            .copied()
            .find(|(id, ..)| *id == unstaged)
            .unwrap();
        let (_, bx, by, bw, bh) = layout
            .iter()
            .copied()
            .find(|(id, ..)| *id == staged)
            .unwrap();
        if columns {
            assert_eq!(ay, by);
            assert_eq!(ah, bh);
            assert_eq!(ax + aw + 1, bx);
        } else {
            assert_eq!(ax, bx);
            assert_eq!(aw, bw);
            assert_eq!(ay + ah, by);
        }
        assert_eq!(session.client_state.focus, staged);
        assert!(aw > 0 && bw > 0);
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The navigation round trip records the history position before opening commit files and checks it alongside the commit identity used for the diff."
)]
fn commit_navigation_preserves_the_history_location_and_selected_commit_diff() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    let path = fixture.0.join("note.txt");
    fs::write(&path, "old snapshot\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    git(&fixture, &["commit", "--quiet", "-m", "older commit"]);
    let old = git(&fixture, &["rev-parse", "HEAD"]);
    fs::write(&path, "new snapshot\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    git(&fixture, &["commit", "--quiet", "-m", "newer commit"]);
    fs::write(&path, "working copy\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    page(&mut session);
    let history = session.client_state.views[&source].location.buffer;
    assert!(matches!(&session.buffers[&history],Buffer::Data{kind,..} if kind=="git-history"));
    for key in ["/", "o", "l", "d", "e", "r", "Enter"] {
        session.input(key);
    }
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .primary
            .as_deref(),
        Some(old.as_str())
    );
    let selection = session.client_state.views[&source]
        .location
        .selection
        .clone();
    let scroll = session.client_state.views[&source].location.scroll;
    session.input("Enter");
    settle(&mut session);
    let files = session.client_state.views[&source].location.buffer;
    assert_ne!(files, history);
    assert!(matches!(&session.buffers[&files],Buffer::Data{kind,..} if kind=="git-commit-files"));
    assert_eq!(
        commit_diff(&session, source),
        format!(
            "{}\n",
            git(&fixture, &["show", "--format=", &old, "--", "note.txt"])
        )
    );
    let layout = panes(&session);
    page(&mut session);
    page(&mut session);
    assert_eq!(session.client_state.views[&source].location.buffer, files);
    assert_eq!(panes(&session), layout);
    assert_eq!(
        commit_diff(&session, source),
        format!(
            "{}\n",
            git(&fixture, &["show", "--format=", &old, "--", "note.txt"])
        )
    );
    session.input("Esc");
    settle(&mut session);
    assert_eq!(session.client_state.views[&source].location.buffer, history);
    assert_eq!(session.client_state.views[&source].location.scroll, scroll);
    assert_eq!(
        session.client_state.views[&source].location.selection,
        selection
    );
    assert_eq!(
        session.client_state.views[&source]
            .location
            .display
            .rows
            .len(),
        1
    );
    let info = session
        .client_state
        .views
        .page(source)
        .previews
        .as_ref()
        .unwrap()
        .members
        .iter()
        .find(|member| member.id == "commit-info")
        .unwrap()
        .view()
        .unwrap()
        .id;
    let Buffer::PreviewRows {
        kind: PreviewRowKind::Content,
        path,
        display,
    } = &session.buffers[&session.client_state.views[&info].location.buffer]
    else {
        panic!("expected selected commit information")
    };
    assert_eq!(path, &old);
    assert_eq!(
        display
            .rows
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        git(
            &fixture,
            &[
                "show",
                "--no-patch",
                "--format=%H%nAuthor: %an%nDate:   %aI%n%n%B",
                &old
            ]
        )
    );
}

#[test]
fn historical_file_layers_are_readonly_and_release_their_state_on_close() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    let path = fixture.0.join("note.txt");
    fs::write(&path, "historical\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    git(&fixture, &["commit", "--quiet", "-m", "initial"]);
    fs::write(&path, "working\n").unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    page(&mut session);
    session.input("Enter");
    settle(&mut session);
    session.input("e");
    settle(&mut session);
    let layer = session.client_state.focus;
    let snapshot = session.client_state.views[&layer].location.buffer;
    assert!(matches!(
        session.buffers[&snapshot],
        Buffer::Snapshot { .. }
    ));
    assert_eq!(session.client_state.views.parent(layer), Some(source));
    assert!(session.command("write note.txt").is_err());
    assert!(session.command("reload").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "working\n");
    session.command("quit!").unwrap();
    assert!(!session.buffers.contains_key(&snapshot));
    assert_eq!(session.client_state.focus, source);
    session.input("g");
    session.input("f");
    settle(&mut session);
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    assert!(matches!(session.buffers[&buffer], Buffer::Snapshot { .. }));
    assert_eq!(panes(&session).len(), 1);
    assert!(session.command("write note.txt").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "working\n");
}

#[test]
fn returning_to_history_refreshes_commits_created_while_its_watches_were_paused() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    let path = fixture.0.join("note.txt");
    fs::write(&path, "first\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    git(&fixture, &["commit", "--quiet", "-m", "first commit"]);
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    page(&mut session);
    assert_eq!(
        session.client_state.views[&source]
            .location
            .display
            .rows
            .len(),
        1
    );
    page(&mut session);
    fs::write(&path, "second\n").unwrap();
    git(&fixture, &["add", "note.txt"]);
    git(&fixture, &["commit", "--quiet", "-m", "second commit"]);
    page(&mut session);
    assert_eq!(
        session.client_state.views[&source]
            .location
            .display
            .rows
            .len(),
        2
    );
    assert_eq!(
        session.client_state.views[&source].location.display.rows[0].id,
        git(&fixture, &["rev-parse", "HEAD"])
    );
}

#[test]
fn a_rejected_rename_can_be_corrected_without_losing_its_source() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("a.txt"), "a").unwrap();
    fs::write(fixture.0.join("b.txt"), "b").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    for key in ["r", "C-u", "b", ".", "t", "x", "t", "Enter"] {
        session.input(key);
    }
    assert!(
        session
            .client_state
            .prompt
            .as_ref()
            .unwrap()
            .error
            .is_some()
    );
    assert!(!session.modified());
    for key in ["C-u", "c", ".", "t", "x", "t", "Enter"] {
        session.input(key);
    }
    assert!(
        session.client_state.prompt.is_none(),
        "{}",
        session.client_state.status
    );
    assert!(session.modified());
    session.command("write").unwrap();
    assert!(!fixture.0.join("a.txt").exists());
    assert_eq!(fs::read_to_string(fixture.0.join("c.txt")).unwrap(), "a");
    assert_eq!(fs::read_to_string(fixture.0.join("b.txt")).unwrap(), "b");
}

#[test]
fn structured_outline_symbols_keep_folding_and_source_navigation() {
    let fixture = Fixture::new();
    let path = fixture.0.join("example.rs");
    fs::write(&path, "fn first() {}\nmod nest {\n    fn inner() {}\n}\n").unwrap();
    let mut session = fixture.session(&[path]);
    let source = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    session.command("outline").unwrap();
    assert_eq!(
        session.client_state.views[&session.client_state.focus]
            .location
            .display
            .rows
            .len(),
        3,
        "{}",
        session.client_state.status
    );
    session.input("j");
    session.input("h");
    assert_eq!(
        session.client_state.views[&session.client_state.focus]
            .location
            .display
            .rows
            .len(),
        2,
        "{}",
        session.client_state.status
    );
    session.input("l");
    session.input("j");
    session.input("Enter");
    assert_eq!(
        session.client_state.views[&session.client_state.focus]
            .location
            .buffer,
        source
    );
    let text = session
        .buffers
        .get_mut(&source)
        .and_then(Buffer::text)
        .unwrap();
    assert_eq!(text.view(session.client_state.focus).cursor().0, 2);
}

#[test]
fn native_file_operations_survive_configuration_reload_until_explicit_save() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    for key in ["a", "n", "e", "w", ".", "t", "x", "t", "Enter"] {
        session.input(key);
    }
    assert!(session.modified(), "{}", session.client_state.status);
    assert!(!fixture.0.join("new.txt").exists());
    let layout = panes(&session);
    session.command("config-reload").unwrap();
    settle(&mut session);
    assert!(session.modified(), "{}", session.client_state.status);
    assert_eq!(panes(&session), layout);
    assert_eq!(session.client_state.focus, source);
    assert!(
        session.client_state.views[&source]
            .location
            .display
            .rows
            .iter()
            .any(|row| row.id == "new.txt" && row.text == "  + new.txt [new, unsaved]")
    );
    session.command("write").unwrap();
    assert!(fixture.0.join("new.txt").exists());
    assert!(!session.modified());
}

#[test]
fn directory_preview_keeps_the_first_entry_when_the_contents_fit_after_resize() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.resize(80, 5);
    let source = session.client_state.focus;
    let rows = (0..8)
        .map(|index| DisplayRow {
            id: index.to_string(),
            text: format!("child-{index}"),
            ..DisplayRow::default()
        })
        .collect();
    session
        .show_preview(
            session.client_state.views.page_id(source),
            "dir".into(),
            PreviewContent::Directory {
                rows,
                column_alignment: zess_ui::ColumnAlignment::default(),
            },
            false,
        )
        .unwrap();
    session.snapshot();
    session
        .execute_command("preview.move-down", &serde_json::json!({}))
        .unwrap();
    let target = session.preview_target(source).unwrap();
    assert_eq!(session.client_state.views[&target].location.scroll, 1);
    session.resize(80, 24);
    let view = view_snapshot(&mut session, target);
    assert_eq!(view.scroll, 0);
    assert_eq!(item_rows(&view.content)[0].text, "child-0");
    for _ in 0..10 {
        session
            .execute_command("preview.move-down", &serde_json::json!({}))
            .unwrap();
    }
    assert_eq!(session.client_state.views[&target].location.scroll, 0);
    let view = view_snapshot(&mut session, target);
    assert_eq!(item_rows(&view.content)[view.scroll].text, "child-0");
}

#[test]
fn git_page_commands_require_their_browser_context() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let source = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    let buffers = session.buffers.len();
    assert!(session.command("git.page-next").is_err());
    assert_eq!(
        session.client_state.views[&session.client_state.focus]
            .location
            .buffer,
        source
    );
    assert_eq!(session.buffers.len(), buffers);
}

#[test]
fn rapid_file_navigation_keeps_the_previous_preview_until_the_latest_selection_loads() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("a.txt"), "old\n".repeat(60)).unwrap();
    fs::write(fixture.0.join("b.txt"), "intermediate\n").unwrap();
    fs::write(fixture.0.join("c.txt"), "latest\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    let target = session.active_preview(source).unwrap();
    session.snapshot();
    session
        .execute_command("preview.move-down", &serde_json::json!({}))
        .unwrap();
    let before = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &Value::Null,
    )["next_handle"]
        .as_u64()
        .unwrap();
    session.input("j");
    assert_eq!(selected_row(&session, source).id, "b.txt");
    let leading = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &Value::Null,
    );
    // Stats itself consumes one handle; the other belongs to the leading preview.
    assert_eq!(leading["next_handle"].as_u64().unwrap(), before + 2);
    let previous = preview_text(&session, source);
    assert!(previous == "old\n".repeat(60) || previous == "intermediate\n");
    let scroll = preview_surface(&session, source).viewport.scroll;
    let old_buffer = preview_buffer(&session, source);
    let old_observations = session.client_state.views[&source].observations.len();
    session.input("j");
    assert_eq!(selected_row(&session, source).id, "c.txt");
    assert_eq!(preview_text(&session, source), previous);
    assert_eq!(preview_buffer(&session, source), old_buffer);
    assert_eq!(
        session.client_state.views[&source].observations.len(),
        old_observations
    );
    let trailing = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &Value::Null,
    );
    assert_eq!(trailing["jobs"], 0);
    assert_eq!(
        trailing["next_handle"].as_u64().unwrap(),
        leading["next_handle"].as_u64().unwrap() + 1
    );
    assert_eq!(preview_surface(&session, source).viewport.scroll, scroll);
    settle(&mut session);
    assert_eq!(session.active_preview(source), Some(target));
    assert_eq!(preview_text(&session, source), "latest\n");
}

#[test]
fn leaving_files_cancels_its_pending_file_selection() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("a.txt"), "old\n").unwrap();
    fs::write(fixture.0.join("b.txt"), "latest\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("j");
    session.command("new").unwrap();
    settle(&mut session);
    assert!(session.active_preview(source).is_none());
    assert_eq!(
        session.services.borrow_mut().call_script(
            &mut zess_services::ScriptJobs::default(),
            "service.stats",
            &Value::Null
        )["jobs"],
        0
    );
    session.command("files").unwrap();
    settle(&mut session);
    session.input("j");
    settle(&mut session);
    assert_eq!(preview_text(&session, source), "latest\n");
}
