use super::*;

fn pane_rows(session: &Session, source: ViewId, name: &str) -> Vec<DisplayRow> {
    let target = session
        .client_state
        .views
        .page(source)
        .previews
        .as_ref()
        .unwrap()
        .members
        .iter()
        .find(|member| member.id == name)
        .unwrap()
        .view()
        .unwrap()
        .id;
    let (Buffer::PreviewRows {
        kind: PreviewRowKind::Content,
        display,
        ..
    }
    | Buffer::Items {
        role: ItemsRole::Preview,
        display,
        ..
    }) = &session.buffers[&session.client_state.views[&target].location.buffer]
    else {
        panic!("expected structured history pane");
    };
    display.rows.clone()
}

fn commit_info(fixture: &Fixture, oid: &str) -> String {
    git(
        fixture,
        &[
            "show",
            "--no-patch",
            "--format=%H%nAuthor: %an%nDate:   %aI%nPush:   Cannot determine status from local refs%n%n%B",
            oid,
        ],
    )
}

#[test]
fn history_file_selection_survives_republication_and_tracks_the_focused_row() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    for name in ["one", "two"] {
        fs::write(fixture.0.join(name), "content\n").unwrap();
    }
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "files"]);
    let mut session = fixture.session(&[]);
    open_history(&mut session);
    let source = session.client_state.focus;
    let target = session
        .client_state
        .views
        .page(source)
        .previews
        .as_ref()
        .unwrap()
        .members[1]
        .view()
        .unwrap()
        .id;
    session.focus_view(target).unwrap();
    assert_eq!(
        session.client_state.views[&target]
            .location
            .selection
            .primary
            .as_deref(),
        Some("one")
    );
    session.input("j");
    assert_eq!(
        session.client_state.views[&target]
            .location
            .selection
            .primary
            .as_deref(),
        Some("two")
    );
    session.dispatch(source, "preview", Value::Null).unwrap();
    settle(&mut session);
    assert_eq!(session.client_state.focus, target);
    assert_eq!(
        session.client_state.views[&target]
            .location
            .selection
            .primary
            .as_deref(),
        Some("two")
    );
    let view = view_snapshot(&mut session, target);
    assert_eq!(
        view.selection,
        zess_protocol::ViewSelection::Items {
            ids: vec!["two".into()],
            primary: Some("two".into()),
        }
    );
}

#[test]
fn changing_commits_starts_the_file_selection_at_the_first_file() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    for name in ["one", "two"] {
        fs::write(fixture.0.join(name), "first\n").unwrap();
    }
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "first"]);
    for name in ["one", "two"] {
        fs::write(fixture.0.join(name), "second\n").unwrap();
    }
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "second"]);
    let mut session = fixture.session(&[]);
    open_history(&mut session);
    let source = session.client_state.focus;
    let target = session
        .client_state
        .views
        .page(source)
        .previews
        .as_ref()
        .unwrap()
        .members[1]
        .view()
        .unwrap()
        .id;
    session.focus_view(target).unwrap();
    session.input("j");
    assert_eq!(
        session.client_state.views[&target]
            .location
            .selection
            .primary
            .as_deref(),
        Some("two")
    );
    session.focus_view(source).unwrap();
    session.input("j");
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&target]
            .location
            .selection
            .primary
            .as_deref(),
        Some("one")
    );
}

fn history_preview_fixture() -> Fixture {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    fs::create_dir(fixture.0.join("dir")).unwrap();
    fs::write(fixture.0.join("base.txt"), "one\ntwo\n").unwrap();
    fs::write(fixture.0.join("dir/change.txt"), "old\nsame\n").unwrap();
    fs::write(fixture.0.join("image.bin"), b"\0old").unwrap();
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("base.txt"), "one\nnew\ntwo\n").unwrap();
    fs::write(fixture.0.join("dir/change.txt"), "new\nsame\n").unwrap();
    fs::write(fixture.0.join("image.bin"), b"\0new").unwrap();
    fs::write(fixture.0.join("added.txt"), "a\nb\n").unwrap();
    git(&fixture, &["add", "."]);
    git(
        &fixture,
        &[
            "commit",
            "--quiet",
            "-m",
            "tip summary",
            "-m",
            "More details",
        ],
    );
    fixture
}

fn open_history_preview(fixture: &Fixture) -> (Session, ViewId) {
    let mut session = fixture.session(&[]);
    open_history(&mut session);
    let source = session.client_state.focus;
    (session, source)
}

#[test]
fn history_compares_the_push_target_and_refreshes_the_same_commit_after_a_push() {
    let fixture = history_preview_fixture();
    git(&fixture, &["branch", "-M", "main"]);
    git(&fixture, &["remote", "add", "origin", "."]);
    git(&fixture, &["remote", "add", "fork", "."]);
    git(
        &fixture,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    git(&fixture, &["branch", "--set-upstream-to=origin/main"]);
    git(&fixture, &["config", "remote.pushDefault", "fork"]);
    git(&fixture, &["config", "push.default", "current"]);
    let other = git(
        &fixture,
        &["commit-tree", "HEAD^{tree}", "-p", "HEAD^", "-m", "remote"],
    );
    git(&fixture, &["update-ref", "refs/remotes/fork/main", &other]);

    let (mut session, source) = open_history_preview(&fixture);
    let rows = &session.client_state.views[&source].location.display.rows;
    let tip = rows[0].highlight.as_ref().unwrap();
    assert_eq!(tip.range, 0..8);
    assert_eq!(tip.style, "git.unpushed");
    assert_eq!(rows[1].highlight.as_ref().unwrap().style, "git.pushed");
    assert!(
        pane_rows(&session, source, "commit-info")
            .iter()
            .any(|row| row.text == "Push:   Not pushed")
    );
    let status = view_snapshot(&mut session, source).statusline.unwrap();
    assert_eq!(
        status
            .right
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "↑1 ↓1 1 selected / 2 items"
    );

    git(&fixture, &["update-ref", "refs/remotes/fork/main", "HEAD"]);
    session.command("git.history.refresh").unwrap();
    settle(&mut session);
    let row = selected_row(&session, source);
    assert_eq!(row.id, git(&fixture, &["rev-parse", "HEAD"]));
    assert_eq!(row.highlight.as_ref().unwrap().style, "git.pushed");
    assert!(
        !pane_rows(&session, source, "commit-info")
            .iter()
            .any(|row| row.text.starts_with("Push:"))
    );
    let status = view_snapshot(&mut session, source).statusline.unwrap();
    assert_eq!(
        status
            .right
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "1 selected / 2 items"
    );
}

#[test]
fn history_shows_commit_information_and_file_line_counts() {
    fn cells(row: &DisplayRow) -> Vec<(&str, &str)> {
        row.cells
            .iter()
            .flat_map(|cell| &cell.spans)
            .map(|span| (span.text.as_str(), span.style.as_str()))
            .collect()
    }

    let fixture = history_preview_fixture();
    let oid = git(&fixture, &["rev-parse", "HEAD"]);
    let (session, source) = open_history_preview(&fixture);
    assert_eq!(session.client_state.focus, source);
    let info = pane_rows(&session, source, "commit-info")
        .iter()
        .map(|row| row.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(info, commit_info(&fixture, &oid));
    let summary = pane_rows(&session, source, "commit-summary");
    assert_eq!(
        summary
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>(),
        [
            "4 files, 1 binary file",
            "",
            "added.txt",
            "base.txt",
            "dir/change.txt",
            "image.bin"
        ]
    );
    assert_eq!(
        cells(&summary[0]),
        [("+4", "git.added"), ("-1", "git.deleted")]
    );
    for (row, (status, style)) in summary[2..].iter().zip([
        ("A", "git.added"),
        ("M", "modified"),
        ("M", "modified"),
        ("M", "modified"),
    ]) {
        assert_eq!(row.prefix[0].text, status);
        assert_eq!(row.prefix[0].style, style);
    }
    assert_eq!(
        cells(&summary[2]),
        [("+2", "git.added"), ("-0", "git.deleted")]
    );
    assert_eq!(
        cells(&summary[3]),
        [("+1", "git.added"), ("-0", "git.deleted")]
    );
    assert_eq!(
        cells(&summary[4]),
        [("+1", "git.added"), ("-1", "git.deleted")]
    );
    assert_eq!(cells(&summary[5]), [("binary", "comment")]);
}

#[test]
fn history_keeps_the_commit_information_above_the_summary_at_different_widths() {
    let fixture = history_preview_fixture();
    let oid = git(&fixture, &["rev-parse", "HEAD"]);
    let (mut session, source) = open_history_preview(&fixture);
    for width in [80, 400] {
        session.resize(width, 40);
        let layout = panes(&session);
        let group = &session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .unwrap();
        assert_eq!(group.members.len(), 2);
        let info = group.members[0].view().unwrap().id;
        let summary = group.members[1].view().unwrap().id;
        let (_, ax, ay, aw, ah) = layout.iter().copied().find(|(id, ..)| *id == info).unwrap();
        let (_, bx, by, bw, _) = layout
            .iter()
            .copied()
            .find(|(id, ..)| *id == summary)
            .unwrap();
        assert_eq!((ax, aw), (bx, bw));
        assert_eq!(ay + ah, by);
        let info = view_snapshot(&mut session, info);
        let info_rows = item_rows(&info.content);
        assert_eq!(info_rows[0].text, oid);
        assert_eq!(info_rows[0].style, "constant");
        let summary = view_snapshot(&mut session, summary);
        let rows = item_rows(&summary.content);
        assert_eq!(rows[0].text, "4 files, 1 binary file");
        assert_eq!(rows[2].text.trim(), "added.txt");
        assert!(
            rows[0]
                .cells
                .iter()
                .flatten()
                .any(|span| span.text == "+4" && span.style == "git.added")
        );
        assert!(
            rows[0]
                .cells
                .iter()
                .flatten()
                .any(|span| span.text == "-1" && span.style == "git.deleted")
        );
    }
}

#[test]
fn rapid_history_selection_keeps_the_latest_summary_without_stealing_help_focus() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    for name in ["first", "second", "third"] {
        fs::write(fixture.0.join(format!("{name}.txt")), format!("{name}\n")).unwrap();
        git(&fixture, &["add", "."]);
        git(&fixture, &["commit", "--quiet", "-m", name]);
    }
    let first = git(&fixture, &["rev-parse", "HEAD~2"]);
    let mut session = fixture.session(&[]);
    open_history(&mut session);
    let source = session.client_state.focus;
    for key in ["j", "j", "space", "?"] {
        session.input(key);
    }
    let help = session.client_state.focus;
    settle(&mut session);
    assert_eq!(session.client_state.focus, help);
    assert!(session.client_state.help.is_some());
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .primary
            .as_deref(),
        Some(first.as_str())
    );
    let info = pane_rows(&session, source, "commit-info")
        .iter()
        .map(|row| row.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let summary = pane_rows(&session, source, "commit-summary");
    assert_eq!(info, commit_info(&fixture, &first));
    assert_eq!(
        summary
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>(),
        ["1 file", "", "first.txt"]
    );
    assert_eq!(
        session.services.borrow_mut().call_script(
            &mut zess_services::ScriptJobs::default(),
            "service.stats",
            &json!({})
        )["jobs"],
        0
    );
    session.input("q");
    assert_eq!(session.client_state.focus, source);
}

#[test]
fn historical_diff_source_opens_the_complete_readonly_blob_from_that_commit() {
    let (fixture, path) = repository();
    let oid = git(&fixture, &["rev-parse", "HEAD"]);
    let mut session = fixture.session(&[]);
    open_history(&mut session);
    let source = session.client_state.focus;
    session.input("Enter");
    settle(&mut session);
    session.input("Enter");
    settle(&mut session);
    assert_ne!(session.client_state.focus, source);
    for key in ["g", "space"] {
        session.input(key);
    }
    settle(&mut session);
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    let Buffer::Snapshot { id, text } = &session.buffers[&buffer] else {
        panic!("{}", session.client_state.status)
    };
    assert_eq!(id.commit, oid);
    assert_eq!(text.text(), "historical\n");
    assert!(session.command("write note.txt").is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "working\n");
    assert!(preview_groups(&session).next().is_none());
}

#[test]
fn an_unjournaled_historical_open_keeps_its_document_when_the_page_detaches() {
    use zess_protocol::{
        CommandAction, CommandOutcome, CommandTarget,
        resource::{PageCommandInput, PageId, PageInput, PageSource, ResourceRequest},
    };

    let (fixture, _) = repository();
    let commit = git(&fixture, &["rev-parse", "HEAD"]);
    let mut session = fixture.session(&[]);
    let page_id = PageId {
        context_epoch: 0,
        sequence: 1,
    };
    let selection = ItemSelection {
        primary: Some("file:note.txt".into()),
        selected: vec!["file:note.txt".into()],
        anchor: Some("file:note.txt".into()),
    };
    session.handle_resource(ResourceRequest::Subscribe {
        subscription_id: 1,
        page_id,
        clone_from: None,
        source: PageSource {
            kind: "git-commit-files".into(),
            argument: json!({ "commit": commit }),
        },
        input: PageInput {
            generation: 0,
            selection: selection.clone(),
            register: None,
            mode: "normal".into(),
            filter: None,
            source_buffer: None,
            width: 40,
            active: true,
            preview_width: 39,
            preview_height: 22,
        },
    });
    wait_until(&mut session, |session| {
        session.take_resource_updates().iter().any(|update| {
            update.output.display.as_ref().is_some_and(|display| {
                !display.loading && display.rows.iter().any(|row| row.id == "file:note.txt")
            })
        })
    });

    let operation = "client:1";
    if let Some(outcome) = session.begin_operation(
        operation,
        &CommandAction::Invoke {
            document: None,
            target: CommandTarget::Page {
                subscription_id: 1,
                input: PageCommandInput {
                    generation: 0,
                    selection,
                    item_source_revision: None,
                    register: None,
                },
            },
            name: "git.commit-files.edit-layer".into(),
            argument: json!({}),
        },
    ) {
        session.finish_operation(operation.into(), outcome);
    }
    wait_until(&mut session, |session| {
        session
            .client_state
            .operation_completions
            .iter()
            .any(|(id, _)| id == operation)
    });
    session.detach_resources(None, |_| false);

    let completions = session.take_operation_completions();
    let [
        (
            id,
            CommandOutcome::PageApplied {
                page_id: origin,
                document: Some(document),
                ..
            },
        ),
    ] = completions.as_slice()
    else {
        panic!("the historical open must complete with its document");
    };
    assert_eq!(id, operation);
    assert_eq!(*origin, page_id);
    assert!(document.fullscreen);
    assert_eq!(
        session.document_snapshot(document.buffer_id).unwrap().text,
        "historical\n"
    );
}

#[test]
fn resizing_a_resource_page_preserves_the_pending_historical_source_request() {
    use zess_protocol::resource::{
        PageInput, PageSource, ResourceEvent, ResourceRequest, ResourceUpdateKind,
    };

    let (fixture, _) = repository();
    let commit = git(&fixture, &["rev-parse", "HEAD"]);
    let mut session = fixture.session(&[]);
    let mut input = PageInput {
        generation: 0,
        selection: ItemSelection {
            primary: Some("file:note.txt".into()),
            selected: vec!["file:note.txt".into()],
            anchor: Some("file:note.txt".into()),
        },
        register: None,
        mode: "normal".into(),
        filter: None,
        source_buffer: None,
        width: 40,
        active: false,
        preview_width: 39,
        preview_height: 22,
    };
    session.handle_resource(ResourceRequest::Subscribe {
        subscription_id: 7,
        page_id: zess_protocol::resource::PageId {
            context_epoch: 0,
            sequence: 7,
        },
        clone_from: None,
        source: PageSource {
            kind: "git-commit-files".into(),
            argument: json!({"commit": commit}),
        },
        input: input.clone(),
    });
    wait_until(&mut session, |session| {
        session.take_resource_updates().iter().any(|update| {
            update.output.display.as_ref().is_some_and(|display| {
                !display.loading && display.rows.iter().any(|row| row.id == "file:note.txt")
            })
        })
    });

    input.generation = 1;
    session.handle_resource(ResourceRequest::Update {
        subscription_id: 7,
        input: input.clone(),
        event: ResourceEvent::CommitSource {
            commit: commit.clone(),
            path: "note.txt".into(),
            line: 1,
            fullscreen: true,
        },
    });
    input.generation = 2;
    input.preview_height = 29;
    session.handle_resource(ResourceRequest::Update {
        subscription_id: 7,
        input,
        event: ResourceEvent::Resize,
    });
    wait_until(&mut session, |session| {
        let update = session
            .take_resource_updates()
            .into_iter()
            .find(|update| matches!(update.kind, ResourceUpdateKind::SourceNavigation));
        let Some(update) = update else {
            return false;
        };
        assert_eq!(update.subscription_id, 7);
        assert_eq!(update.generation, 1);
        let document = update.document.unwrap();
        assert_eq!(document.line, 1);
        assert!(document.fullscreen);
        let Buffer::Snapshot { id, text } = &session.buffers[&document.buffer_id] else {
            panic!("expected a historical file");
        };
        assert_eq!(id.commit, commit);
        assert_eq!(text.text(), "historical\n");
        true
    });
}

#[test]
fn quitting_either_history_pane_returns_to_the_original_editor() {
    for pane in 0..2 {
        let (fixture, _) = repository();
        let mut session = fixture.session(&[]);
        let source = session.client_state.focus;
        let buffer = session.client_state.views[&source].location.buffer;
        let buffers = session.buffers.keys().copied().collect::<HashSet<_>>();
        open_history(&mut session);
        let preview = session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .unwrap()
            .members[pane]
            .view()
            .unwrap()
            .id;
        session.focus_view(preview).unwrap();
        session.command("quit").unwrap();
        settle(&mut session);

        assert!(!session.exiting());
        assert_eq!(session.client_state.focus, source);
        assert_eq!(session.client_state.views[&source].location.buffer, buffer);
        assert!(preview_groups(&session).next().is_none());
        assert_eq!(session.client_state.views.values().count(), 1);
        assert_eq!(
            session.buffers.keys().copied().collect::<HashSet<_>>(),
            buffers
        );
        assert_eq!(
            session.services.borrow_mut().call_script(
                &mut zess_services::ScriptJobs::default(),
                "service.stats",
                &json!({})
            )["jobs"],
            0
        );
    }
}

#[test]
fn empty_history_finishes_loading_both_preview_panes() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "--quiet"]);
    let mut session = fixture.session(&[]);
    open_history(&mut session);
    let source = session.client_state.focus;
    assert_eq!(
        session.client_state.views[&source].location.display.rows,
        [] as [zess_ui::DisplayRow; 0]
    );
    assert!(!session.client_state.views[&source].location.display.loading);
    let group = &session
        .client_state
        .views
        .page(source)
        .previews
        .as_ref()
        .unwrap();
    assert_eq!(group.members.len(), 2);
    assert!(group.members.iter().all(|member| {
        !session.client_state.views[&member.view().unwrap().id]
            .location
            .display
            .loading
    }));
    assert_eq!(session.client_state.focus, source);
}
