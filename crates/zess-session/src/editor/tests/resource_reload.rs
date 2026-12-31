use super::*;
use zess_protocol::resource::{
    FilterKind, PageCommandInput, PageFilter, PageId, PageInput, PageSource, ResourceEvent,
    ResourceRequest, ResourceUpdate,
};
use zess_protocol::{CommandAction, CommandOutcome, CommandTarget};

const DRAFT_PLUGIN: &str = r#"
require "zess/buffer"
register-buffer "draft"
  lambda : input
    let*
      : draft : if (equal? (input-event input) "edit") "unsaved" (buffer-input-state input)
        modified : string? draft
      buffer-result draft null null
        output-modified
          buffer-output
            buffer-display (if modified draft "clean") "" '() #f ""
            . #f '()
          . modified
register-buffer-command "draft.edit" "Edit draft" "draft" "edit"
"#;

fn subscribe(
    session: &mut Session,
    subscription_id: u64,
    sequence: u64,
    kind: &str,
    input: PageInput,
) -> Vec<ResourceUpdate> {
    session.handle_resource(ResourceRequest::Subscribe {
        subscription_id,
        page_id: PageId {
            context_epoch: 0,
            sequence,
        },
        clone_from: None,
        source: PageSource {
            kind: kind.into(),
            argument: Value::Null,
        },
        input,
    });
    session.take_resource_updates()
}

fn page_input() -> PageInput {
    PageInput {
        generation: 1,
        selection: zess_plugin::ItemSelection::default(),
        register: None,
        mode: "normal".into(),
        filter: None,
        source_buffer: None,
        width: 40,
        active: true,
        preview_width: 39,
        preview_height: 22,
    }
}

fn add_review_comment(session: &mut Session) {
    let input = json!({
        "source": {"kind": "document", "path": "note"},
        "start_line": 1, "end_line": 1, "code": "line",
        "body": "Check this", "model": "test", "role": "reviewer"
    });
    session
        .call_cli("review", &["add".into()], Some(&input.to_string()))
        .unwrap();
}

#[test]
fn plugin_transactions_refresh_subscribed_pages_and_idle_notifications() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "init.w",
        r#"
require "zess/buffer"
register-plugin "notes"
  lambda : plugin
    register-notification plugin
      lambda ()
        plugin-state plugin 'latest #f
    register-api plugin "add"
      lambda : text
        plugin-transaction plugin
          lambda : tx
            transaction-set! tx 'latest text
            transaction-set! tx 'revision : + 1 : transaction-get tx 'revision 0
    register-buffer plugin "recent"
      lambda : input
        let
          : text : or (plugin-state plugin 'latest #f) "empty"
          buffer-result null null null
            output-source-revision
              buffer-output
                buffer-display "Notes" "" (list (display-row "latest" text "" 0)) #f ""
                . #f '()
              plugin-state plugin 'revision 0
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    for client in ["left", "right"] {
        session.select_client(client, None);
        let initial = subscribe(&mut session, 1, 1, "notes@recent", page_input());
        assert_eq!(
            initial[0].output.item_source_revision,
            Some(zess_plugin::ItemSourceRevision(0))
        );
    }
    session
        .scripts
        .as_mut()
        .unwrap()
        .api::<_, ()>("notes@add", "hello".to_owned())
        .unwrap();
    let changes = session.poll_shared_changes();
    for client in ["left", "right"] {
        session.select_client(client, None);
        assert!(session.tick_client(&changes));
        let updates = session.take_resource_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(
            updates[0].output.item_source_revision,
            Some(zess_plugin::ItemSourceRevision(1))
        );
        assert_eq!(
            updates[0].output.display.as_ref().unwrap().rows[0].text,
            "hello"
        );
        assert_eq!(session.snapshot().status.message, "hello");
        session.client_state.status = "busy".into();
        assert_eq!(session.snapshot().status.message, "busy");
    }
    session.client_state.status = SessionStatus::default();
    session.reload().unwrap();
    session.tick();
    assert_eq!(session.snapshot().status.message, "hello");
    session
        .scripts
        .as_mut()
        .unwrap()
        .api::<_, ()>("notes@add", false)
        .unwrap();
    session.tick();
    assert!(session.snapshot().status.is_empty());
}

#[test]
fn review_updates_reach_both_subscribed_terminals_and_survive_configuration_reload() {
    let fixture = Fixture::new();
    let config = fixture.write("init.w", "");
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    for client in ["left", "right"] {
        session.select_client(client, None);
        subscribe(&mut session, 1, 1, "review", page_input());
    }

    add_review_comment(&mut session);
    let changes = session.poll_shared_changes();
    for client in ["left", "right"] {
        session.select_client(client, None);
        assert!(session.tick_client(&changes));
        let (replaceable, update) = session
            .take_resource_publications(false)
            .find(|(_, update)| update.subscription_id == 1)
            .unwrap();
        assert!(replaceable);
        let display = update.output.display.unwrap();
        assert_eq!(display.rows.len(), 1);
        assert_eq!(display.rows[0].id, "C1");
        assert_eq!(session.snapshot().status.message, "Review · 1 unread");
    }

    session.client_state.status = "busy".into();
    assert_eq!(session.snapshot().status.message, "busy");
    session.client_state.status = SessionStatus::default();

    fixture.write(
        "init.w",
        "configure\n  editor\n    review-notifications #f\n",
    );
    session.reload().unwrap();
    assert!(session.snapshot().status.is_empty());
    let result = session.call_cli("review", &["list".into()], None).unwrap();
    assert_eq!(result["threads"][0]["unread"], true);
}

#[test]
fn review_refresh_follows_the_registered_instance_across_buffer_names() {
    use std::{cell::RefCell, rc::Rc};

    use zess_plugin::PluginRegistrar;
    use zess_plugins::builtin::Review;

    let fixture = Fixture::new();
    let mut session = Session::new(fixture.0.clone(), &[], None).unwrap();
    let runtime = session.scripts.as_mut().unwrap();
    runtime.buffer("inbox", session.builtins.review.clone());
    runtime.buffer("review", Rc::new(RefCell::new(Review::default())));
    for (id, kind) in [(1, "inbox"), (2, "review")] {
        let initial = subscribe(&mut session, id, id, kind, page_input());
        assert!(initial[0].output.display.is_some());
    }

    add_review_comment(&mut session);
    session.tick();
    let updates = session.take_resource_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].subscription_id, 1);
    assert_eq!(updates[0].output.display.as_ref().unwrap().rows[0].id, "C1");
}

#[test]
fn directory_cache_entries_follow_the_registered_data_source() {
    use std::{cell::RefCell, rc::Rc};

    use zess_plugin::{
        BufferPlugin, FileTree, FileTreeListing, ItemFilterDomain, PageDataSource, PluginOutput,
        PluginRegistrar,
    };

    struct DirectoryPlugin(PageDataSource);

    impl BufferPlugin for DirectoryPlugin {
        fn page_data_source(&self) -> PageDataSource {
            self.0
        }

        fn rebuilds_page_projection(&self) -> bool {
            true
        }

        fn update(
            &mut self,
            _: &PluginInput,
            _: &mut dyn zess_plugin::PluginHost,
        ) -> anyhow::Result<PluginOutput> {
            Ok(PluginOutput {
                display: Some(zess_ui::Display {
                    rows: vec![zess_ui::DisplayRow {
                        id: "note.txt".into(),
                        text: "note.txt".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                file_tree: Some(FileTree {
                    directories: [(String::new(), FileTreeListing::Ready)].into(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        }
    }

    let root = Fixture::new();
    let mut session = Session::new(root.0.clone(), &[], None).unwrap();
    session.handle_resource(ResourceRequest::CacheInterest { entries: vec![] });
    for (sequence, kind, source) in [
        (1, "alternate-directory", PageDataSource::DirectoryTree),
        (
            2,
            "files",
            PageDataSource::Rows(ItemFilterDomain::WorkspacePath),
        ),
    ] {
        session
            .scripts
            .as_mut()
            .unwrap()
            .buffer(kind, Rc::new(RefCell::new(DirectoryPlugin(source))));
        let update = subscribe(&mut session, sequence, sequence, kind, page_input())
            .pop()
            .unwrap();
        assert_eq!(update.metadata.unwrap().data_source, source);
        match source {
            PageDataSource::DirectoryTree => {
                let [directory] = update.cache.directories.as_slice() else {
                    panic!("a file-tree projection should publish a root directory");
                };
                let [row] = directory.data.as_ref().unwrap().rows.as_slice() else {
                    panic!("the root directory should contain the projected file");
                };
                assert_eq!(row.row.id, "note.txt");
                assert!(update.cache.rows.is_none());
            }
            PageDataSource::Rows(_) => {
                assert!(update.cache.directories.is_empty());
                let rows = update.cache.rows.unwrap().data.unwrap();
                assert_eq!(rows[0].id, "note.txt");
            }
            PageDataSource::WorkspaceFiles | PageDataSource::WorktreeChanges => {
                unreachable!("only fixture-declared sources are tested")
            }
        }
    }
}

#[test]
fn workspace_files_lists_requested_directories_and_opens_the_captured_item() {
    use zess_protocol::resource::PageCacheKey;

    let workspace = Fixture::new();
    fs::create_dir_all(workspace.0.join("open")).unwrap();
    fs::create_dir_all(workspace.0.join("closed")).unwrap();
    let path = workspace.write("open/note.txt", "hello\n");
    workspace.write("closed/another.txt", "closed\n");
    let mut session = workspace.session(&[]);
    let mut input = page_input();
    let initial = subscribe(&mut session, 1, 1, "files", input.clone());
    assert!(initial.iter().any(|update| {
        update.output.workspace_files.is_some()
            && update.metadata.as_ref().is_some_and(|metadata| {
                metadata.data_source == zess_plugin::PageDataSource::WorkspaceFiles
            })
    }));
    session.handle_resource(ResourceRequest::CacheInterest { entries: vec![] });
    input.generation += 1;
    session.handle_resource(ResourceRequest::Update {
        subscription_id: 1,
        input: input.clone(),
        event: ResourceEvent::FileDirectories {
            paths: vec![String::new(), "open".into()],
        },
    });
    wait_until(&mut session, |session| {
        session.take_resource_updates().into_iter().any(|update| {
            let Some(files) = update.output.workspace_files else {
                return false;
            };
            assert!(!files.directories.contains_key("closed"));
            update.cache.directories.into_iter().any(|directory| {
                matches!(directory.entry.key, PageCacheKey::FileTreeDirectory(key) if key.path == "open")
                    && directory.data
                        .and_then(|data| data.entries)
                        .is_some_and(|entries| entries.iter().any(|entry| entry.path == "open/note.txt"))
            })
        })
    });
    session
        .page_request(
            1,
            &PageCommandInput {
                generation: input.generation,
                selection: ItemSelection {
                    primary: Some("open/note.txt".into()),
                    selected: vec!["open/note.txt".into()],
                    anchor: Some("open/note.txt".into()),
                },
                item_source_revision: None,
                register: None,
            },
            HostRequest::BufferEvent {
                kind: "files".into(),
                event: "open".into(),
                argument: Value::Null,
            },
        )
        .unwrap();
    let opened = session
        .take_resource_updates()
        .into_iter()
        .find_map(|update| update.document)
        .unwrap();
    assert!(!opened.fullscreen);
    let document = session
        .buffers
        .get_mut(&opened.buffer_id)
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(document.path(), Some(path.as_path()));
}

fn invoke(
    session: &mut Session,
    subscription_id: u64,
    input: &PageInput,
    name: &str,
) -> Option<CommandOutcome> {
    session.begin_operation(
        name,
        &CommandAction::Invoke {
            document: None,
            target: CommandTarget::Page {
                subscription_id,
                input: PageCommandInput {
                    generation: input.generation,
                    selection: input.selection.clone(),
                    item_source_revision: None,
                    register: input.register,
                },
            },
            name: name.into(),
            argument: json!({}),
        },
    )
}

#[test]
fn workspace_files_publishes_stage_paths_without_directory_rows() {
    use zess_git::{
        GitEntry, GitLineCountPhase, GitStatusRevision, GitWorktreeSnapshot, GitWorktreeUpdate,
        TrackedChange, WorktreeEntryStatus,
    };
    use zess_plugin::FileTreeListing;

    let workspace = Fixture::new();
    let mut session = workspace.session(&[]);
    let base = GitWorktreeSnapshot {
        workspace: workspace.0.clone(),
        worktree: workspace.0.clone(),
        path_warning: None,
        scan: GitStatusRevision::next(),
        line_counts: GitLineCountPhase::Pending,
        entries: ["changed.txt", "untouched.txt"]
            .into_iter()
            .map(|path| GitEntry {
                path: path.into(),
                original_path: None,
                status: WorktreeEntryStatus::Untracked,
                line_stats: None,
            })
            .collect(),
    };
    session.services.borrow_mut().observe_git_worktree(&base);
    session.handle_resource(ResourceRequest::CacheInterest { entries: vec![] });
    subscribe(&mut session, 1, 1, "files", page_input());
    wait_until(&mut session, |session| {
        session.take_resource_updates().into_iter().any(|update| {
            update
                .output
                .workspace_files
                .is_some_and(|files| files.directories.get("") == Some(&FileTreeListing::Ready))
        })
    });
    let mut staged = base.clone();
    staged.scan = GitStatusRevision::next();
    staged.entries[0].status = WorktreeEntryStatus::Tracked {
        index: TrackedChange::Added,
        worktree: TrackedChange::Unmodified,
    };
    session.services.borrow_mut().observe_git_worktree(&staged);
    session.tick_resources(false, false);
    let [update] = session.take_resource_updates().try_into().unwrap();
    assert!(update.output.workspace_files.is_none());
    assert!(update.cache.directories.is_empty());
    let Some(GitWorktreeUpdate::Delta(delta)) = update.output.git_worktree else {
        panic!("Files should publish its accepted worktree change as a delta");
    };
    assert_eq!(delta.base, base.scan);
    assert_eq!(delta.scan, staged.scan);
    assert_eq!(delta.upserted, [staged.entries[0].clone()]);
    assert_eq!(delta.removed, [] as [std::string::String; 0]);
}

#[test]
fn configuration_reload_refuses_to_discard_live_or_retained_script_drafts() {
    let root = Fixture::new();
    let config = root.write("init.w", DRAFT_PLUGIN);
    let mut session = Session::new(root.0.clone(), &[], Some(config.clone())).unwrap();
    let input = page_input();
    subscribe(&mut session, 1, 1, "draft", input.clone());
    assert_eq!(
        invoke(&mut session, 1, &input, "draft.edit"),
        Some(CommandOutcome::Applied)
    );
    assert!(session.take_resource_updates().iter().any(|update| {
        update.output.modified == Some(true)
            && update.output.display.as_ref().unwrap().title == "unsaved"
    }));
    fs::write(
        &config,
        format!("{DRAFT_PLUGIN}\nconfigure\n  editor\n    mouse #f\n"),
    )
    .unwrap();
    assert!(matches!(
        invoke(&mut session, 1, &input, "config-reload"),
        Some(CommandOutcome::Failed { error: zess_error::ErrorReport { message, .. } }) if message.contains("save or undo")
    ));
    assert!(session.snapshot().editor_options.mouse);
    session.handle_resource(ResourceRequest::Release { subscription_id: 1 });
    let error = session.command("config-reload").unwrap_err();
    assert!(error.to_string().contains("save or undo"));
    assert!(session.snapshot().editor_options.mouse);
    let updates = subscribe(&mut session, 2, 1, "draft", input.clone());
    assert!(updates.iter().any(|update| {
        update.output.modified == Some(true)
            && update.output.display.as_ref().unwrap().title == "unsaved"
    }));
}

#[test]
fn removing_a_buffer_plugin_requires_closing_its_live_and_retained_pages() {
    let root = Fixture::new();
    let config = root.write("init.w", DRAFT_PLUGIN);
    let mut session = Session::new(root.0.clone(), &[], Some(config.clone())).unwrap();
    let input = page_input();
    for id in [1, 2] {
        assert!(
            subscribe(&mut session, id, id, "draft", input.clone())
                .iter()
                .any(|update| update.metadata.is_some())
        );
    }
    session.handle_resource(ResourceRequest::Release { subscription_id: 2 });
    let buffer_id = session.snapshot().workspace.current.unwrap();
    fs::write(&config, "configure\n  editor\n    mouse #f\n").unwrap();
    for sequence in [1, 2] {
        let outcome = if sequence == 1 {
            invoke(&mut session, 1, &input, "config-reload")
        } else {
            session.begin_operation(
                "reload",
                &CommandAction::Request {
                    target: CommandTarget::Document { buffer_id },
                    request: HostRequest::Action {
                        name: "config-reload".into(),
                        argument: Value::Null,
                    },
                },
            )
        };
        assert!(
            matches!(&outcome, Some(CommandOutcome::Failed { error })
            if error.message == "reload failed"
                && error.source.as_deref().is_some_and(|source| {
                    source.message.contains("removes the draft buffer plugin")
                })),
            "{outcome:?}"
        );
        assert!(session.snapshot().editor_options.mouse);
        session.handle_resource(ResourceRequest::Discard {
            page_id: PageId {
                context_epoch: 0,
                sequence,
            },
        });
    }
    session.command("config-reload").unwrap();
    assert!(!session.snapshot().editor_options.mouse);
}

#[test]
fn reload_reports_page_initialization_failure_after_installing_the_configuration() {
    let root = Fixture::new();
    let config = root.write("init.w", DRAFT_PLUGIN);
    let mut session = Session::new(root.0.clone(), &[], Some(config.clone())).unwrap();
    let input = page_input();
    assert!(
        subscribe(&mut session, 1, 1, "draft", input.clone())
            .iter()
            .any(|update| update.metadata.is_some())
    );

    fs::write(
        &config,
        "configure\n  editor\n    mouse #f\nregister-buffer \"draft\"\n  lambda : input\n    error \"draft initialization failed\"\n",
    )
    .unwrap();
    let Some(CommandOutcome::Failed { error }) = invoke(&mut session, 1, &input, "config-reload")
    else {
        panic!("the reload receipt must report the page error");
    };
    assert!(
        error
            .message
            .starts_with("could not refresh draft page after installing the configuration")
    );
    let mut sources =
        std::iter::successors(error.source.as_deref(), |source| source.source.as_deref());
    assert!(
        sources.any(|source| source.message.contains("draft initialization failed")),
        "{error:#}"
    );
    assert!(!session.snapshot().editor_options.mouse);
    assert!(session.take_resource_updates().iter().any(|update| {
        update.subscription_id == 1
            && update
                .output
                .requests
                .iter()
                .any(|request| matches!(request, HostRequest::Error { error: published } if published == &error))
    }));
}

#[test]
fn a_fresh_page_restores_an_unfiltered_selection_when_the_item_still_exists() {
    let root = Fixture::new();
    let config = root.write(
        "init.w",
        r#"
require "zess/buffer"
register-buffer "jump"
  lambda : input
    buffer-result null null null
      buffer-output
        buffer-display "Jump" ""
          list
            display-row "first" "First" "" 0
            display-row "second" "Second" "" 0
          . #f ""
        if (equal? (input-event input) "init")
          item-selection "first" (list "first") "first"
          . #f
        . '()
"#,
    );
    let mut session = Session::new(root.0.clone(), &[], Some(config)).unwrap();
    let mut input = page_input();
    input.selection = ItemSelection {
        primary: Some("second".into()),
        selected: vec!["second".into()],
        anchor: Some("second".into()),
    };
    let updates = subscribe(&mut session, 1, 1, "jump", input.clone());
    assert_eq!(
        updates
            .iter()
            .rev()
            .find_map(|update| update.output.selection.as_ref()),
        Some(&input.selection)
    );
}

#[test]
fn reopening_a_retained_page_retries_initialization_after_a_failed_reload() {
    let root = Fixture::new();
    let source = r#"
require-builtin zess/filter
require "zess/buffer"
define fail-next-init #f
register-buffer "retry-init"
  lambda : input
    let*
      : event : input-event input
        view : buffer-input-view input
      when (and fail-next-init (equal? event "init"))
        set! fail-next-init #f
        error "initialization rejected once"
      let*
        : filter : if (equal? event "init") "" view
        when (and (string? filter) (equal? event "filter_changed"))
          set! filter : query-text : input-query input
        buffer-result null filter null
          buffer-output
            buffer-display (if (string? filter) "Ready" "Uninitialized") ""
              if (equal? filter "matched")
                list
                  display-row "first" "First match" "" 0
                  display-row "second" "Second match" "" 0
                list : display-row "first" "First match" "" 0
              . #f ""
            . #f '()
"#;
    let config = root.write("init.w", source);
    let mut session = Session::new(root.0.clone(), &[], Some(config.clone())).unwrap();
    let mut input = page_input();
    input.filter = Some(PageFilter {
        kind: FilterKind::Plain,
        text: "matched".into(),
    });
    input.selection = ItemSelection {
        primary: Some("second".into()),
        selected: vec!["second".into()],
        anchor: Some("second".into()),
    };
    let initial = subscribe(&mut session, 1, 1, "retry-init", input.clone());
    let metadata = initial
        .iter()
        .find_map(|update| update.metadata.as_ref())
        .unwrap();

    fs::write(
        &config,
        source.replace("define fail-next-init #f", "define fail-next-init #t"),
    )
    .unwrap();
    let error = session.command("config-reload").unwrap_err();
    assert!(format!("{error:#}").contains("initialization rejected once"));
    session.handle_resource(ResourceRequest::Release { subscription_id: 1 });

    let reopened = subscribe(&mut session, 2, 1, "retry-init", input.clone());
    let display = reopened
        .iter()
        .rev()
        .find_map(|update| update.output.display.as_ref())
        .unwrap();
    assert_eq!(display.title, "Ready");
    assert_eq!(
        display
            .rows
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        reopened
            .iter()
            .rev()
            .find_map(|update| update.output.selection.as_ref()),
        Some(&input.selection)
    );
    let reopened_metadata = reopened
        .iter()
        .find_map(|update| update.metadata.as_ref())
        .unwrap();
    assert_eq!(reopened_metadata.buffer_id, metadata.buffer_id);
    assert_eq!(reopened_metadata.view_id, metadata.view_id);
}

#[test]
fn returning_to_a_plugin_view_retries_initialization_after_a_host_request_fails() {
    let root = Fixture::new();
    let source = r#"
require "zess/buffer"
require "zess/ui"
define fail-next-init #f
register-buffer "retry-view"
  lambda : input
    cond
      : not (equal? (input-event input) "init")
        buffer-result null null null : buffer-output #f #f '()
      fail-next-init
        set! fail-next-init #f
        buffer-result null null null
          buffer-output #f #f : list : request-action "unknown-init-action" : obj
      else
        buffer-result null null null
          buffer-output
            buffer-display "Before reload" "" '() #f ""
            . #f '()
register-command "retry-view" 'workspace "Open the retry view"
  lambda : argument
    request-open-buffer "retry-view" argument
"#;
    let config = root.write("init.w", source);
    let mut session = Session::new(root.0.clone(), &[], Some(config.clone())).unwrap();
    session.command("retry-view").unwrap();
    let view = session.client_state.focus;
    let before = view_snapshot(&mut session, view);
    assert_eq!(before.title, "Before reload");

    fs::write(
        &config,
        source
            .replace("define fail-next-init #f", "define fail-next-init #t")
            .replace("Before reload", "After reload"),
    )
    .unwrap();
    assert!(session.command("config-reload").is_err());

    session
        .navigate(
            view,
            Navigation::Push {
                focus: false,
                kind: "files".into(),
                argument: json!({}),
            },
        )
        .unwrap();
    session.navigate(view, Navigation::Back).unwrap();

    let restored = view_snapshot(&mut session, view);
    assert_eq!(restored.buffer_id, before.buffer_id);
    assert_eq!(restored.title, "After reload");
}

#[test]
fn navigating_away_during_initialization_initializes_the_original_view_once() {
    let root = Fixture::new();
    let source = r#"
require "zess/buffer"
require "zess/ui"
define round-trip #f
define init-count 0
define : run-command name
  list
    request-action "command-prompt" : obj
    request-action "prompt.insert-text" : obj 'text name
    request-action "prompt.submit" : obj
register-buffer "round-trip-view"
  lambda : input
    if (equal? (input-event input) "init")
      begin
        set! init-count (+ init-count 1)
        buffer-result null null null
          buffer-output
            buffer-display (number->string init-count) "" '() #f ""
            . #f
            if (and round-trip (= init-count 1))
              append (run-command "push-inner") (run-command "push-files")
              . '()
      buffer-result null null null : buffer-output #f #f '()
register-buffer "inner-view"
  lambda : input
    buffer-result null null null
      buffer-output #f #f
        if (equal? (input-event input) "view_entered") (run-command "back-outer") '()
register-command "round-trip" 'workspace "Open the round-trip view"
  lambda : argument
    request-open-buffer "round-trip-view" argument
register-command "push-inner" 'workspace "Enter the inner view"
  lambda : argument
    obj 'type "navigate" 'navigation
      obj 'action "push" 'kind "inner-view" 'argument : obj
register-command "push-files" 'workspace "Enter the files view"
  lambda : argument
    obj 'type "navigate" 'navigation
      obj 'action "push" 'kind "files" 'argument : obj
register-command "back-outer" 'workspace "Return to the outer view"
  lambda : argument
    obj 'type "navigate" 'navigation : obj 'action "back"
"#;
    let config = root.write("init.w", source);
    let mut session = Session::new(root.0.clone(), &[], Some(config.clone())).unwrap();
    session.command("round-trip").unwrap();
    let view = session.client_state.focus;
    let before = view_snapshot(&mut session, view);

    fs::write(
        &config,
        source.replace("define round-trip #f", "define round-trip #t"),
    )
    .unwrap();
    session.command("config-reload").unwrap();
    assert_ne!(
        view_snapshot(&mut session, view).buffer_id,
        before.buffer_id
    );
    session.command("back-outer").unwrap();

    let reloaded = view_snapshot(&mut session, view);
    assert_eq!(reloaded.buffer_id, before.buffer_id);
    assert_eq!(reloaded.title, "1");
}

#[test]
fn configuration_reload_keeps_the_git_gutter_open() {
    let root = Fixture::new();
    let config = root.write("init.w", "");
    let mut session = Session::new(root.0.clone(), &[], Some(config.clone())).unwrap();
    let mut input = page_input();
    input.active = false;
    let before = subscribe(&mut session, 1, 1, "git-gutter", input)
        .into_iter()
        .find_map(|update| update.metadata)
        .unwrap();

    fs::write(config, "configure\n  editor\n    mouse #f\n").unwrap();
    session.command("config-reload").unwrap();

    assert!(!session.snapshot().editor_options.mouse);
    let after = session
        .take_resource_updates()
        .into_iter()
        .find_map(|update| update.metadata)
        .unwrap();
    assert_eq!(after.buffer_id, before.buffer_id);
    assert_eq!(after.view_id, before.view_id);
}

#[test]
fn write_quit_requires_the_current_directory_deletion_plan_before_closing() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("dir")).unwrap();
    let child = fixture.write("dir/child", "content");
    let mut session = fixture.session(&[]);
    let mut input = page_input();
    let published = |updates: &[ResourceUpdate]| {
        updates.iter().any(|update| {
            update
                .output
                .workspace_files
                .as_ref()
                .and_then(|tree| tree.entries.get(""))
                .is_some_and(|entries| entries.iter().any(|entry| entry.path == "dir"))
        })
    };
    let updates = subscribe(&mut session, 1, 1, "files", input.clone());
    if !published(&updates) {
        wait_until(&mut session, |session| {
            published(&session.take_resource_updates())
        });
    }
    input.selection = ItemSelection {
        primary: Some("dir".into()),
        selected: vec!["dir".into()],
        anchor: Some("dir".into()),
    };
    assert_eq!(
        invoke(&mut session, 1, &input, "files.delete"),
        Some(CommandOutcome::Applied)
    );
    assert_eq!(invoke(&mut session, 1, &input, "write-quit"), None);
    assert!(prompt_text(&mut session).contains("dir"));
    let target = PageCommandInput {
        generation: input.generation,
        selection: input.selection.clone(),
        item_source_revision: None,
        register: None,
    };
    session
        .submit_page_prompt(1, &target, "create", None, "late", false)
        .unwrap();
    session.input_result("Enter").unwrap();
    assert!(
        matches!(session.take_operation_completions().as_slice(), [(id, CommandOutcome::Failed { .. })] if id == "write-quit")
    );
    assert!(child.exists());
    assert!(!fixture.0.join("late").exists());
    assert!(session.modified());

    let model = PageId {
        context_epoch: 0,
        sequence: 1,
    };
    assert_eq!(
        session.begin_operation("stack-save", &CommandAction::SavePage { model }),
        None
    );
    session.input_result("Esc").unwrap();
    assert!(
        matches!(session.take_operation_completions().as_slice(), [(id, CommandOutcome::Message { .. })] if id == "stack-save")
    );
    assert!(child.exists());
    assert!(!fixture.0.join("late").exists());
    assert!(session.modified());

    assert_eq!(invoke(&mut session, 1, &input, "write-quit"), None);
    session.input_result("Enter").unwrap();
    assert!(matches!(session.take_operation_completions().as_slice(),
        [(id, CommandOutcome::PageApplied { subscription_id: 1, navigation, .. })] if id == "write-quit" && navigation == &[Navigation::Back]));
    assert!(!fixture.0.join("dir").exists());
    assert!(fixture.0.join("late").is_file());
    assert!(!session.modified());
}

#[test]
fn native_file_drafts_survive_reload_and_prevent_changing_their_backend() {
    let root = Fixture::new();
    let config = root.write("init.w", "");
    let file = root.write("pending.txt", "draft contents");
    let mut session = Session::new(root.0.clone(), &[], Some(config.clone())).unwrap();
    let mut input = page_input();
    let published_file = |updates: &[ResourceUpdate]| {
        updates.iter().any(|update| {
            update.subscription_id == 1
                && update
                    .output
                    .workspace_files
                    .as_ref()
                    .and_then(|files| files.entries.get(""))
                    .is_some_and(|entries| entries.iter().any(|entry| entry.path == "pending.txt"))
        })
    };
    let updates = subscribe(&mut session, 1, 1, "files", input.clone());
    if !published_file(&updates) {
        wait_until(&mut session, |session| {
            published_file(&session.take_resource_updates())
        });
    }

    input.selection = ItemSelection {
        primary: Some("pending.txt".into()),
        selected: vec!["pending.txt".into()],
        anchor: Some("pending.txt".into()),
    };
    assert_eq!(
        invoke(&mut session, 1, &input, "files.delete"),
        Some(CommandOutcome::Applied)
    );
    assert!(
        session
            .take_resource_updates()
            .iter()
            .any(|update| { update.output.modified == Some(true) })
    );

    session.handle_resource(ResourceRequest::Release { subscription_id: 1 });
    fs::write(
        &config,
        format!(
            "{}\nconfigure\n  editor\n    mouse #f\n",
            DRAFT_PLUGIN.replace("\"draft\"", "\"files\"")
        ),
    )
    .unwrap();
    let error = session.command("config-reload").unwrap_err();
    assert!(format!("{error:#}").contains("save or undo pending files buffer changes"));
    assert!(session.snapshot().editor_options.mouse);

    fs::write(&config, "configure\n  editor\n    mouse #f\n").unwrap();
    session.command("config-reload").unwrap();
    assert!(!session.snapshot().editor_options.mouse);
    let updates = subscribe(&mut session, 2, 1, "files", input.clone());
    assert!(
        updates
            .iter()
            .any(|update| update.output.modified == Some(true))
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "draft contents");
    assert_eq!(
        invoke(&mut session, 2, &input, "write"),
        Some(CommandOutcome::Applied)
    );
    assert!(!file.exists());
    assert!(!session.snapshot().modified);
}

#[test]
fn outlining_keeps_the_filter_and_selection_across_configuration_reload() {
    let root = Fixture::new();
    let path = root.write(
        "outline.rs",
        "fn alpha() {}\nfn bravo() {}\nfn bravura() {}\n",
    );
    let config = root.write("init.w", "");
    let mut session = Session::new(root.0.clone(), &[path], Some(config.clone())).unwrap();
    let mut input = page_input();
    input.source_buffer = session.snapshot().workspace.current;
    input.filter = Some(PageFilter {
        kind: FilterKind::Plain,
        text: "brav".into(),
    });
    let updates = subscribe(&mut session, 1, 1, "outline", input.clone());
    let display = updates
        .iter()
        .rev()
        .find_map(|update| update.output.display.as_ref())
        .unwrap();
    let id = display
        .rows
        .iter()
        .find(|row| row.text.ends_with("bravura"))
        .unwrap()
        .id
        .clone();
    input.selection = ItemSelection {
        primary: Some(id.clone()),
        selected: vec![id.clone()],
        anchor: Some(id),
    };
    session.handle_resource(ResourceRequest::Update {
        subscription_id: 1,
        event: ResourceEvent::Select {
            navigation: ItemNavigation::Step,
        },
        input: input.clone(),
    });
    session.take_resource_updates();
    fs::write(&config, "configure\n  editor\n    mouse #f\n").unwrap();
    assert!(matches!(
        invoke(&mut session, 1, &input, "config-reload"),
        Some(CommandOutcome::Message { message }) if message == "user plugins reloaded"
    ));
    let live = session.take_resource_updates();
    session.handle_resource(ResourceRequest::Release { subscription_id: 1 });
    session.command("config-reload").unwrap();
    let retained = subscribe(&mut session, 2, 1, "outline", input.clone());
    for updates in [live, retained] {
        let display = updates
            .iter()
            .rev()
            .find_map(|update| update.output.display.as_ref())
            .unwrap();
        let actual: Vec<_> = display
            .rows
            .iter()
            .map(|row| row.text.split_whitespace().last().unwrap())
            .collect();
        assert_eq!(actual, ["bravo", "bravura"]);
        let selection = updates
            .iter()
            .rev()
            .find_map(|update| update.output.selection.as_ref())
            .unwrap();
        assert_eq!(selection, &input.selection);
    }
}
