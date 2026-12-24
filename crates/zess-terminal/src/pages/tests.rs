use std::fmt::Write as _;

use super::*;
use hegel::{TestCase, generators as gs};
use zess_git::{DiffSide, DiffSource, DiffTarget, FileDiff, GitDiff};
use zess_plugin::{
    FileSnapshot, PluginOutput, PreviewContent, PreviewLayout, PreviewPane, SnapshotId,
};
use zess_ui::DisplayRow;

mod preview_cache;

fn git_file_metadata(file_page: zess_plugin::GitFilePage) -> zess_protocol::resource::PageMetadata {
    zess_protocol::resource::PageMetadata {
        view_id: 12,
        buffer_id: 7,
        options: json!({}),
        cache_policy: PageCachePolicy::GitFiles(file_page),
        item_filter_domain: ItemFilterDomain::WorkspacePath,
    }
}

fn rows(id: u64, generation: u64, names: &[&str]) -> ResourceUpdate {
    ResourceUpdate {
        cache: zess_protocol::resource::ResourceCacheUpdate::default(),
        kind: ResourceUpdateKind::Page,
        document_scoped: false,
        subscription_id: id,
        generation,
        metadata: None,
        document: None,
        patch_revision: None,
        output: PluginOutput {
            display: Some(Display {
                rows: names
                    .iter()
                    .map(|&name| DisplayRow {
                        id: name.into(),
                        text: name.into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
            selection: Some(ItemSelection {
                primary: names.first().map(|name| (*name).to_owned()),
                selected: names
                    .first()
                    .map(|name| (*name).to_owned())
                    .into_iter()
                    .collect(),
                anchor: names.first().map(|name| (*name).to_owned()),
            }),
            ..Default::default()
        },
    }
}

fn project_pages(pages: &mut Pages, positions: Vec<PagePosition>, suspended: bool) {
    if suspended || pages.active_page_id() != positions.last().map(|position| position.page_id) {
        pages.suspend();
    }
    let mut resources = PageResources::default();
    pages.take_resources(&mut resources);
    pages.set_stack_positions(positions, suspended, &mut resources);
}

#[test]
fn rearranging_hidden_pages_preserves_the_visible_subscription() {
    let mut pages = Pages::default();
    pages.open("files", Value::Null);
    pages.open("outline", Value::Null);
    pages.open("git", Value::Null);
    let subscription = pages.subscription().unwrap();
    pages.take_requests();

    let mut positions = pages.stack_positions();
    positions.swap(0, 1);
    project_pages(&mut pages, positions.clone(), false);

    assert_eq!(pages.stack_positions(), positions);
    assert_eq!(pages.subscription(), Some(subscription));
    assert!(pages.take_requests().is_empty());

    project_pages(&mut pages, positions.clone(), true);
    assert_eq!(pages.stack_positions(), positions);
    assert!(matches!(
        pages.take_requests().as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::Release { subscription_id },
        }] if *subscription_id == subscription
    ));
}

#[test]
fn a_restored_hidden_files_copy_reports_pending_changes_without_subscribing() {
    let mut pages = Pages::default();
    pages.open("files", Value::Null);
    let mut update = rows(pages.subscription().unwrap(), 0, &["note.txt"]);
    update.output.modified = Some(true);
    pages.apply(update);
    let original = pages.stack_positions().pop().unwrap();
    let copy = pages.clone_stack_position(&original);
    project_pages(&mut pages, vec![copy.clone()], true);
    let snapshot = serde_json::to_value(pages.snapshot()).unwrap();

    let mut restored = Pages::default();
    restored.restore(serde_json::from_value(snapshot).unwrap());
    assert!(restored.take_requests().is_empty());
    assert!(restored.stack_page_info(&copy).2);

    restored.resume();
    let mut update = rows(restored.subscription().unwrap(), 0, &["note.txt"]);
    update.output.modified = Some(false);
    restored.apply(update);
    restored.resize(80, 20);
    let mut stale = rows(restored.subscription().unwrap(), 0, &["note.txt"]);
    stale.output.modified = Some(true);
    restored.apply(stale);
    project_pages(&mut restored, vec![original.clone()], true);
    assert!(!restored.stack_page_info(&original).2);
    assert!(restored.snapshot().modified_models.is_empty());
}

#[test]
fn reopening_a_covered_or_visible_source_creates_independent_views_of_the_same_model() {
    let mut pages = Pages::default();
    pages.open("files", Value::Null);
    let original = pages.active_page_id().unwrap();
    pages.suspend();
    pages.take_requests();

    pages.open("files", Value::Null);
    let second = pages.active_page_id().unwrap();
    assert_ne!(second, original);
    assert!(matches!(
        pages.take_requests().as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::Subscribe { page_id, clone_from: Some(origin), .. },
        }] if *page_id == second && origin.model == original
    ));

    pages.apply(rows(pages.subscription().unwrap(), 0, &["second"]));
    pages.open("files", Value::Null);
    let third = pages.active_page_id().unwrap();
    assert_ne!(third, second);
    assert_ne!(third, original);
    pages.apply(rows(pages.subscription().unwrap(), 0, &["third"]));

    let positions = pages.stack_positions();
    assert_eq!(
        positions
            .iter()
            .map(|page| page.page_id)
            .collect::<Vec<_>>(),
        [original, second, third]
    );
    assert!(positions.iter().all(|page| page.model_id() == original));
    assert_eq!(positions[1].selection.primary.as_deref(), Some("second"));
    assert_eq!(positions[2].selection.primary.as_deref(), Some("third"));
}

#[test]
fn an_outline_above_a_covered_page_uses_the_current_document() {
    for covered in ["outline", "files"] {
        let mut pages = Pages::default();
        pages.set_source_buffer(Some(1));
        pages.open(covered, Value::Null);
        pages.suspend();
        pages.set_source_buffer(Some(2));
        pages.take_requests();

        pages.open("outline", Value::Null);
        assert!(matches!(
            pages.take_requests().as_slice(),
            [ClientMessage::Resource {
                request: ResourceRequest::Subscribe { clone_from: None, input, .. },
            }] if input.source_buffer == Some(2)
        ));
        let positions = pages.stack_positions();
        assert_eq!(positions.len(), 2);
        assert_eq!(positions[0].source_buffer, Some(1));
        assert_eq!(positions[1].source_buffer, Some(2));
    }
}

#[test]
fn saving_a_files_copy_clears_the_hidden_originals_modified_state() {
    let mut pages = Pages::default();
    pages.open("files", Value::Null);
    let mut update = rows(pages.subscription().unwrap(), 0, &["note.txt"]);
    update.output.modified = Some(true);
    pages.apply(update);
    pages.suspend();

    let original = pages.stack_positions().pop().unwrap();
    let mut sibling = pages.sibling();
    let copy = sibling.clone_stack_position(&original);
    let pasted = sibling.clone_stack_position(&copy);
    assert_ne!(pasted.page_id, copy.page_id);
    assert_ne!(pasted.page_id, original.page_id);
    project_pages(&mut sibling, vec![pasted.clone()], false);
    let (_, model, modified) = sibling.stack_page_info(&pasted);
    assert_eq!(model, original.page_id);
    assert!(modified);

    sibling.mark_stack_page_saved(model);
    assert!(!pages.stack_page_info(&original).2);
    assert!(!sibling.stack_page_info(&pasted).2);
}

#[test]
fn a_late_edit_updates_the_hidden_model_after_moving_to_another_pane() {
    let mut pages = Pages::default();
    pages.open("files", Value::Null);
    let origin = pages.subscription().unwrap();
    pages.open("git", Value::Null);
    let mut positions = pages.stack_positions();
    let covered = positions.remove(0);
    let mut resources = PageResources::default();
    pages.take_resources(&mut resources);
    pages.set_stack_positions(positions, false, &mut resources);
    let mut sibling = pages.sibling();
    sibling.set_stack_positions(vec![covered.clone()], true, &mut resources);

    let mut update = rows(origin, 0, &["file"]);
    update.output.modified = Some(true);
    pages.apply(update);
    assert!(sibling.stack_page_info(&covered).2);
    assert_eq!(pages.scope(), Some("git"));
}

#[test]
fn an_unsubscribed_copy_keeps_the_files_model_until_its_last_view_is_removed() {
    let mut pages = Pages::default();
    pages.open("files", Value::Null);
    let subscription = pages.subscription().unwrap();
    let mut update = rows(subscription, 0, &["note.txt"]);
    update.output.modified = Some(true);
    pages.apply(update);
    let original = pages.stack_positions().pop().unwrap();
    let copy = pages.clone_stack_position(&original);
    project_pages(&mut pages, vec![copy.clone()], true);
    pages.take_requests();

    pages.discard_stack_page(&original, false, false);
    assert!(matches!(
        pages.take_requests().as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::Release { subscription_id },
        }] if *subscription_id == subscription
    ));
    assert!(pages.stack_page_info(&copy).2);

    project_pages(&mut pages, Vec::new(), false);
    pages.discard_stack_page(&copy, true, false);
    assert!(matches!(
        pages.take_requests().as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::DiscardModel { model },
        }] if *model == original.page_id
    ));
    assert!(!pages.stack_page_info(&copy).2);
}

#[test]
fn moving_a_visible_project_outline_to_another_pane_keeps_its_subscription() {
    let targets = vec![(
        DiffSide::Staged,
        DiffTarget {
            path: "new.rs".into(),
            original_path: Some("old.rs".into()),
        },
    )];
    let mut pages = Pages::default();
    pages.open_project_symbols(targets);
    let subscription = pages.subscription().unwrap();
    let positions = pages.stack_positions();
    let mut resources = PageResources::default();
    pages.take_resources(&mut resources);
    pages.take_requests();

    let mut sibling = pages.sibling();
    sibling.set_stack_positions(positions, false, &mut resources);
    assert_eq!(sibling.subscription(), Some(subscription));
    assert!(sibling.take_requests().is_empty());
}

#[test]
fn consuming_a_selected_register_keeps_the_next_selection_pending() {
    let mut pages = Pages::default();
    pages.open("files", Value::Null);
    pages.apply(rows(pages.subscription().unwrap(), 0, &["note.txt"]));

    assert!(pages.command("data.select-register", 1));
    assert!(pages.feed_key("a"));
    assert!(pages.command("data.select-register", 1));

    assert_eq!(pages.take_register(), Some('a'));
    assert!(pages.feed_key("b"));
    assert_eq!(pages.take_register(), Some('b'));
}

#[test]
fn git_recovery_does_not_make_a_document_scoped_outline_reusable_for_another_buffer() {
    use zess_git::{GitLineCountPhase, GitStatusRevision, GitWorktreeSnapshot, GitWorktreeUpdate};
    use zess_protocol::resource::PageMetadata;

    let mut pages = Pages::default();
    pages.set_workspace("/repo".into());
    pages.set_source_buffer(Some(7));
    pages.open(zess_plugin::OUTLINE, Value::Null);
    let outline = pages.active_page_id().unwrap();
    let subscription = pages.subscription().unwrap();
    let mut initial = rows(subscription, 0, &["first buffer symbol"]);
    initial.document_scoped = true;
    initial.metadata = Some(PageMetadata {
        view_id: 10,
        buffer_id: 11,
        options: json!({}),
        item_filter_domain: ItemFilterDomain::default(),
        cache_policy: PageCachePolicy::Rows,
    });
    pages.apply(initial);

    let recovered = pages.apply(ResourceUpdate {
        kind: ResourceUpdateKind::Page,
        subscription_id: subscription,
        generation: 0,
        document_scoped: false,
        metadata: None,
        cache: zess_protocol::resource::ResourceCacheUpdate::default(),
        patch_revision: None,
        document: None,
        output: PluginOutput {
            git_worktree: Some(GitWorktreeUpdate::Snapshot(GitWorktreeSnapshot {
                worktree: "/repo".into(),
                workspace: "/repo".into(),
                scan: GitStatusRevision::next(),
                line_counts: GitLineCountPhase::Complete,
                entries: Vec::new(),
                path_warning: None,
            })),
            ..PluginOutput::default()
        },
    });
    assert!(recovered.git_worktree_changes.inventory.is_some());

    assert!(pages.close(false));
    pages.set_source_buffer(Some(8));
    pages.open(zess_plugin::OUTLINE, Value::Null);
    assert_ne!(pages.active_page_id(), Some(outline));
    assert_eq!(pages.primary_item(), None);
}

#[test]
fn a_split_keeps_revalidating_filtered_rows_until_the_provider_withdraws_its_file_tree_policy() {
    use zess_protocol::resource::PageMetadata;

    let mut pages = Pages::default();
    pages.open("alternate-directory", Value::Null);
    pages.filter(Some(&PageFilter {
        kind: FilterKind::Plain,
        text: "note".into(),
    }));
    let Some(CommandTarget::Page {
        subscription_id,
        input,
    }) = pages.command_target(None)
    else {
        panic!("the filtered page should be subscribed");
    };
    let mut filtered = rows(subscription_id, input.generation, &["note.txt"]);
    filtered.metadata = Some(PageMetadata {
        view_id: 2,
        buffer_id: 3,
        options: json!({}),
        item_filter_domain: ItemFilterDomain::default(),
        cache_policy: PageCachePolicy::FileTree,
    });
    pages.apply(filtered);

    let mut split = pages.split().unwrap();
    assert!(split.verifying_file_rows());
    split.reconnect();
    assert!(split.verifying_file_rows());

    let mut replacement = rows(split.subscription().unwrap(), 0, &["ordinary item"]);
    replacement.metadata = Some(PageMetadata {
        view_id: 4,
        buffer_id: 3,
        options: json!({}),
        item_filter_domain: ItemFilterDomain::default(),
        cache_policy: PageCachePolicy::Rows,
    });
    split.apply(replacement);
    split.update(ResourceEvent::Refresh);
    assert!(!split.verifying_file_rows());
    let Some(CommandTarget::Page { input, .. }) = split.command_target(None) else {
        panic!("the split should still be subscribed");
    };
    assert_eq!(input.selection.primary.as_deref(), Some("ordinary item"));
}

#[test]
fn commands_carry_the_git_status_revision_of_the_displayed_rows() {
    use zess_protocol::resource::CachedRows;

    let mut pages = Pages::default();
    pages.open("git", Value::Null);
    let subscription = pages.subscription().unwrap();
    let row = "directory:src";
    let cached_entry = PageCacheEntry {
        page_id: pages.active_page_id().unwrap(),
        key: PageCacheKey::Rows,
        revision: 1,
    };
    let current_revision = ItemSourceRevision(20);
    let refreshed_revision = ItemSourceRevision(21);
    let command = |pages: &Pages| {
        let Some(CommandTarget::Page { input, .. }) = pages.command_target(None) else {
            panic!("the Git page should be subscribed");
        };
        assert_eq!(input.selection.primary.as_deref(), Some(row));
        input.item_source_revision
    };

    let mut initial = rows(subscription, 0, &[row]);
    initial.output.item_source_revision = Some(current_revision);
    initial.cache.rows = Some(CachedRows {
        entry: cached_entry.clone(),
        data: Some(std::mem::take(
            &mut initial.output.display.as_mut().unwrap().rows,
        )),
    });
    pages.apply(initial);
    assert_eq!(command(&pages), Some(current_revision));

    pages.update(ResourceEvent::Resize);
    let mut obsolete = rows(subscription, 0, &[row]);
    obsolete.output.item_source_revision = Some(refreshed_revision);
    pages.apply(obsolete);
    assert_eq!(command(&pages), Some(current_revision));

    let mut loading = rows(subscription, 1, &[]);
    loading.output.display.as_mut().unwrap().loading = true;
    pages.apply(loading);
    assert_eq!(command(&pages), Some(current_revision));

    // A hidden file changed, so the same directory row has a different source revision.
    let mut verified = rows(subscription, 1, &[row]);
    verified.output.display.as_mut().unwrap().rows.clear();
    verified.output.item_source_revision = Some(refreshed_revision);
    verified.cache.rows = Some(CachedRows {
        entry: cached_entry,
        data: None,
    });
    pages.apply(verified);
    assert_eq!(command(&pages), Some(refreshed_revision));

    pages.reconnect();
    assert_eq!(command(&pages), None);
}

fn edit_symbol_source(documents: &mut Documents, id: u64, path: &str) {
    use zess_protocol::document::{DocumentEvent, DocumentSnapshot};

    documents.open(id);
    documents.receive(DocumentEvent::Snapshot(DocumentSnapshot {
        buffer_id: id,
        version: 1,
        modified: false,
        readonly: false,
        language: None,
        path: Some(path.into()),
        text: "fn old() {}\n".into(),
        history: zess_protocol::document::DocumentHistory::default(),
    }));
    documents
        .execute(id, id, zess_text::TextCommand::Append)
        .unwrap();
    documents.input(id, id, "x").unwrap();
    assert!(!documents.command_ready(id));
}

#[test]
fn a_worktree_symbol_scan_waits_for_source_edits_and_closing_cancels_it() {
    use zess_protocol::document::DocumentEvent;

    let targets = vec![
        (
            DiffSide::Staged,
            zess_git::DiffTarget {
                path: "index.rs".into(),
                original_path: None,
            },
        ),
        (
            DiffSide::Unstaged,
            zess_git::DiffTarget {
                path: "worktree.rs".into(),
                original_path: None,
            },
        ),
    ];
    let mut pages = Pages::default();
    pages.set_workspace("/workspace".into());
    let mut documents = Documents::default();
    edit_symbol_source(&mut documents, 1, "/workspace/worktree.rs");
    pages.open_project_symbols(targets.clone());
    assert!(pages.take_ready_requests(&documents).is_empty());
    assert!(pages.close(false));

    documents.requests();
    documents.receive(DocumentEvent::Applied {
        buffer_id: 1,
        sequence: 1,
        version: 2,
        modified: true,
    });
    assert!(
        !pages
            .take_ready_requests(&documents)
            .iter()
            .any(|message| matches!(
                message,
                ClientMessage::Resource {
                    request: ResourceRequest::ProjectSymbols { .. },
                }
            ))
    );

    pages.open_project_symbols(targets.clone());
    assert!(matches!(
        pages.take_ready_requests(&documents).as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::ProjectSymbols { targets: requested, .. },
        }] if requested == &targets
    ));
}

#[test]
fn a_worktree_symbol_scan_ignores_unrelated_edits_and_waits_for_its_closed_source() {
    let targets = vec![(
        DiffSide::Unstaged,
        DiffTarget {
            path: "source.rs".into(),
            original_path: None,
        },
    )];
    let mut pages = Pages::default();
    pages.set_workspace("/workspace".into());
    let mut documents = Documents::default();
    edit_symbol_source(&mut documents, 1, "/workspace/other.rs");
    pages.open_project_symbols(targets.clone());
    assert!(matches!(
        pages.take_ready_requests(&documents).as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::ProjectSymbols { targets: requested, .. },
        }] if requested == &targets
    ));
    assert!(pages.close(false));
    pages.take_requests();

    edit_symbol_source(&mut documents, 2, "/workspace/source.rs");
    pages.open_project_symbols(targets.clone());
    assert!(pages.take_ready_requests(&documents).is_empty());
    documents.retain(&[]);
    assert!(pages.take_ready_requests(&documents).is_empty());

    documents.recover_closed(2, false).unwrap();
    assert!(documents.has_closed_edits());
    assert!(matches!(
        pages.take_ready_requests(&documents).as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::ProjectSymbols { targets: requested, .. },
        }] if requested == &targets
    ));
}

#[test]
fn a_rejected_subscription_returns_to_the_origin_and_can_be_retried() {
    let mut pages = Pages::default();
    pages.open("files", Value::Null);
    let origin = pages.active_page_id();
    pages.open("outline", Value::Null);
    let rejected_id = pages.subscription().unwrap();
    let rejected = || {
        let mut update = rows(rejected_id, 0, &[]);
        update.kind = ResourceUpdateKind::SubscriptionRejected;
        update.output = PluginOutput {
            requests: vec![HostRequest::Message {
                text: "source text language does not support an outline".into(),
            }],
            ..PluginOutput::default()
        };
        update
    };

    assert!(matches!(
        pages.apply(rejected()).requests.as_slice(),
        [HostRequest::Message { .. }]
    ));
    assert_eq!(pages.active_page_id(), origin);
    assert!(pages.subscription().is_some());

    pages.open("outline", Value::Null);
    let retry = pages.subscription().unwrap();
    assert_ne!(retry, rejected_id);
    assert!(pages.apply(rejected()).requests.is_empty());
    assert_eq!(pages.subscription(), Some(retry));
}

#[test]
fn git_count_publications_keep_each_files_cells_after_a_delta_or_reordered_snapshot() {
    use zess_git::{
        GitEntry, GitLineCountPhase, GitStatusRevision, GitWorktreeSnapshot, GitWorktreeUpdate,
        LineStats, WorktreeEntryStatus,
    };

    for send_delta in [true, false] {
        let mut pages = Pages::default();
        pages.command("git", 1);
        let id = pages.subscription().unwrap();
        let pending = GitWorktreeSnapshot {
            worktree: std::path::PathBuf::default(),
            workspace: std::path::PathBuf::default(),
            scan: GitStatusRevision::next(),
            line_counts: GitLineCountPhase::Pending,
            entries: ["z.txt", "a.txt"]
                .map(|path| GitEntry {
                    path: path.into(),
                    original_path: None,
                    status: WorktreeEntryStatus::Untracked,
                    line_stats: None,
                })
                .into(),
            path_warning: None,
        };
        let publish = |pages: &mut Pages, worktree| {
            let mut update = rows(id, 0, &[]);
            update.metadata = Some(git_file_metadata(zess_plugin::GitFilePage::Changes));
            update.output.git_worktree = Some(worktree);
            pages.apply(update);
        };
        publish(&mut pages, GitWorktreeUpdate::Snapshot(pending.clone()));

        let mut counted = pending.clone();
        counted.line_counts = GitLineCountPhase::Complete;
        for (entry, additions) in counted.entries.iter_mut().zip([2, 7]) {
            entry.line_stats = Some(LineStats {
                additions,
                deletions: 0,
            });
        }
        let update = if send_delta {
            GitWorktreeUpdate::Delta(counted.delta_from(&pending).unwrap())
        } else {
            counted.entries.reverse();
            GitWorktreeUpdate::Snapshot(counted)
        };
        publish(&mut pages, update);

        let display = &pages.stack.last().unwrap().display;
        assert_eq!(
            display
                .rows
                .iter()
                .map(|row| (row.id.as_str(), row.cells[0].spans[0].text.as_str()))
                .collect::<Vec<_>>(),
            [("file:a.txt", "+7"), ("file:z.txt", "+2")],
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The render sequence keeps one page across initial load, refresh, and staging to compare when each indicator appears and what remains visible."
)]
fn git_status_delays_queries_and_shows_writes_immediately() {
    use std::time::{Duration, Instant};
    use zess_git::{
        GitEntry, GitLineCountPhase, GitStatusRevision, GitWorktreeSnapshot, LineStats,
        WorktreeEntryStatus,
    };
    use zess_protocol::resource::PageMetadata;

    let mut pages = Pages::default();
    pages.resize(100, 12);
    pages.command("git", 1);
    let id = pages.subscription().unwrap();
    let config = StatusConfig {
        builtin_statuslines: ["default".into()].into(),
        status_formats: [("loading".into(), " FETCH".into())].into(),
        ..Default::default()
    };
    let mut statuslines = Statuslines::default();
    let now = Instant::now();
    let delay = Duration::from_millis(200);
    let mut render = |pages: &mut Pages, at| {
        let mut frame = Frame {
            width: 100,
            height: 12,
            ..Default::default()
        };
        statuslines.begin_frame(at);
        assert!(pages.render(&mut frame, Some(&config), &mut statuslines, true));
        statuslines.finish_frame();
        frame
            .rows
            .into_iter()
            .flat_map(|row| row.spans)
            .map(|span| span.text)
            .collect::<String>()
    };

    assert!(!render(&mut pages, now).contains("FETCH"));
    assert_eq!(render(&mut pages, now + delay).matches("FETCH").count(), 1);

    let mut update = rows(id, 0, &["note.txt"]);
    let mut snapshot = GitWorktreeSnapshot {
        worktree: std::path::PathBuf::default(),
        workspace: std::path::PathBuf::default(),
        scan: GitStatusRevision::next(),
        line_counts: GitLineCountPhase::Complete,
        entries: vec![GitEntry {
            path: "note.txt".into(),
            original_path: None,
            status: WorktreeEntryStatus::Untracked,
            line_stats: Some(LineStats {
                additions: 2,
                deletions: 1,
            }),
        }],
        path_warning: None,
    };
    update.output.git_worktree = Some(zess_git::GitWorktreeUpdate::Snapshot(snapshot.clone()));
    update.metadata = Some(PageMetadata {
        item_filter_domain: ItemFilterDomain::default(),
        cache_policy: PageCachePolicy::GitFiles(zess_plugin::GitFilePage::Changes),
        view_id: 12,
        buffer_id: 7,
        options: json!({"status-formats": {"loading": "GENERIC", "git-refreshing": "WAIT "}}),
    });
    update.output.requests.push(HostRequest::PreviewGroup {
        panes: vec![PreviewPane::Surface {
            id: "unstaged".into(),
            path: "note.txt".into(),
            header: "Unstaged".into(),
            loading: false,
            content: PreviewContent::Text {
                text: "selected diff".into(),
            },
        }],
        layout: PreviewLayout::Rows,
        focus: false,
    });
    pages.apply(update);
    let loaded = render(&mut pages, now + delay);
    assert!(loaded.contains("note.txt"));
    assert!(!loaded.contains("FETCH"));

    let mut refreshing = rows(id, 0, &[]);
    let display = refreshing.output.display.as_mut().unwrap();
    display.loading = true;
    display.status = json!({"git": {
        "state": "refreshing", "query_id": 1, "additions": 2, "deletions": 1,
    }});
    pages.apply(refreshing);
    let refresh_started = now + delay;
    assert!(!render(&mut pages, refresh_started).contains("WAIT"));
    let before_threshold = render(&mut pages, refresh_started + Duration::from_millis(199));
    assert!(before_threshold.contains("note.txt"));
    assert!(before_threshold.contains("+2  -1"));
    assert!(!before_threshold.contains("WAIT"));
    assert!(!before_threshold.contains("GENERIC"));

    let refreshing = render(&mut pages, refresh_started + delay);
    assert!(refreshing.contains("note.txt"));
    assert_eq!(refreshing.matches("WAIT +2  -1").count(), 1);
    assert!(!refreshing.contains("GENERIC"));

    let mut replacement = rows(id, 0, &[]);
    let display = replacement.output.display.as_mut().unwrap();
    display.loading = true;
    display.status = json!({"git": {
        "state": "refreshing", "query_id": 2, "additions": 2, "deletions": 1,
    }});
    pages.apply(replacement);
    assert!(!render(&mut pages, refresh_started + delay).contains("WAIT"));

    let mut stage = rows(id, 0, &[]);
    let display = stage.output.display.as_mut().unwrap();
    display.loading = true;
    display.status = json!({"git": {
        "state": "ready", "write_command": "git … add -A --pathspec-from-file=- --pathspec-file-nul",
        "additions": 2, "deletions": 1,
    }});
    pages.apply(stage);
    let writing = render(&mut pages, refresh_started + delay);
    assert_eq!(writing.matches("git … add -A").count(), 1);
    assert!(writing.contains("note.txt"));
    assert!(writing.contains("│Unstaged"));
    assert!(writing.contains("selected diff"));
    assert!(!writing.contains("WAIT"));
    assert!(!writing.contains("GENERIC"));

    let mut update = rows(id, 0, &["updated.txt"]);
    snapshot.entries[0].path = "updated.txt".into();
    snapshot.entries[0].line_stats = None;
    snapshot.line_counts = GitLineCountPhase::Pending;
    snapshot.scan = GitStatusRevision::next();
    update.output.git_worktree = Some(zess_git::GitWorktreeUpdate::Snapshot(snapshot));
    update.output.display.as_mut().unwrap().status = json!({"git": {
        "state": "refreshing", "additions": 2, "deletions": 1, "unknown_files": 0,
    }});
    pages.apply(update);
    let settled = render(&mut pages, refresh_started + delay);
    assert!(settled.contains("updated.txt"));
    assert!(!settled.contains("WAIT"));
    assert!(!settled.contains("GENERIC"));
    assert!(!settled.contains("git … add -A"));
    assert!(!settled.contains("+2  -1"));
}

#[test]
fn page_statusline_reflects_local_selection_before_the_server_replies() {
    use zess_protocol::resource::PageMetadata;

    let mut pages = Pages::default();
    pages.resize(80, 24);
    pages.command("files", 1);
    let mut update = rows(pages.subscription().unwrap(), 0, &["first", "second"]);
    update.metadata = Some(PageMetadata {
        item_filter_domain: ItemFilterDomain::default(),
        cache_policy: zess_plugin::PageCachePolicy::FileTree,
        view_id: 12,
        buffer_id: 7,
        options: json!({"status-formats": {"items": "{selected} of {items}"}}),
    });
    pages.apply(update);
    pages.command("data.select-mode", 1);
    pages.command("data.move-down", 1);

    let config = StatusConfig {
        builtin_statuslines: ["default".into()].into(),
        mode_labels: [("select".into(), "SELECT".into())].into(),
        ..Default::default()
    };
    let mut statuslines = Statuslines::default();
    let mut frame = Frame {
        width: 80,
        height: 24,
        ..Default::default()
    };
    assert!(pages.render(&mut frame, Some(&config), &mut statuslines, true));
    let status = frame
        .rows
        .last()
        .unwrap()
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    assert!(status.contains("SELECT"));
    assert!(status.contains("2 of 2"));
    assert!(statuslines.requests().is_empty());
}

#[test]
fn browser_rows_and_status_share_the_right_inset_beside_a_preview() {
    use zess_protocol::resource::PageMetadata;
    use zess_ui::{DisplayCell, Span};

    let mut pages = Pages::default();
    pages.resize(81, 8);
    pages.command("git", 1);
    let mut update = rows(pages.subscription().unwrap(), 0, &["note.txt"]);
    update.metadata = Some(PageMetadata {
        item_filter_domain: ItemFilterDomain::default(),
        cache_policy: zess_plugin::PageCachePolicy::Rows,
        view_id: 12,
        buffer_id: 7,
        options: Value::Null,
    });
    let display = update.output.display.as_mut().unwrap();
    display.right_inset = 1;
    display.status = json!({"git": {"additions": 15517, "deletions": 9778}});
    display.rows[0].style = "modified".into();
    display.rows[0].cells = [
        ("M", "modified"),
        ("+1", "git.added"),
        ("-1", "git.deleted"),
    ]
    .into_iter()
    .map(|(text, style)| DisplayCell {
        spans: vec![Span {
            base_style: None,
            text: text.into(),
            style: style.into(),
        }],
    })
    .collect();
    update.output.requests.push(HostRequest::Preview {
        path: "note.txt".into(),
        content: PreviewContent::Text {
            text: "preview".into(),
        },
        focus: false,
    });
    pages.apply(update);
    let config = StatusConfig {
        builtin_statuslines: ["default".into()].into(),
        ..Default::default()
    };
    let mut statuslines = Statuslines::default();
    for (width, expected) in [
        (81, "note.txt                      M  +1  -1 "),
        (25, "note.txt    "),
        (9, "not "),
        (3, "n"),
    ] {
        pages.resize(width, 8);
        let mut frame = Frame {
            width,
            height: 8,
            ..Default::default()
        };
        assert!(pages.render(&mut frame, Some(&config), &mut statuslines, true));
        let row = &frame.rows[0].spans;
        let divider = row.iter().position(|span| span.style == "window").unwrap();
        let body = &row[..divider];
        let text: String = body.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(text, expected);
        assert_eq!(body[0].style, "selection.modified");
        if width == 81 {
            for (text, style) in [
                ("+1", "selection.git.added"),
                ("-1", "selection.git.deleted"),
            ] {
                assert!(
                    body.iter()
                        .any(|span| span.text == text && span.style == style)
                );
            }
            let status = &frame.rows.last().unwrap().spans;
            let divider = status
                .iter()
                .position(|span| span.style == "window")
                .unwrap();
            let text: String = status[..divider]
                .iter()
                .map(|span| span.text.as_str())
                .collect();
            assert_eq!(text.len(), 40);
            assert!(text.ends_with("-9778 "), "{text:?}");
        }
    }
}

#[test]
fn moving_to_another_item_keeps_an_earlier_preview_from_taking_focus() {
    let mut pages = Pages::default();
    pages.resize(80, 24);
    pages.command("git", 1);
    let id = pages.subscription().unwrap();
    pages.apply(rows(id, 0, &["first", "second"]));
    pages.command("data.move-down", 1);
    let mut old = rows(id, 0, &["first", "second"]);
    old.output.requests.push(HostRequest::Preview {
        path: "first".into(),
        content: PreviewContent::Text {
            text: "first file".into(),
        },
        focus: true,
    });
    pages.apply(old);
    assert_eq!(pages.scope(), Some("git"));
    assert_eq!(
        pages.snapshot().stack[0].selection.primary.as_deref(),
        Some("second")
    );
    assert!(pages.snapshot().stack[0].preview.is_none());
}

#[test]
fn reopening_files_shows_cached_rows_before_the_new_subscription_finishes_loading() {
    let mut pages = Pages::default();
    pages.resize(80, 24);
    pages.command("files", 1);
    let previous = pages.subscription().unwrap();
    pages.apply(rows(previous, 0, &["cached"]));
    pages.command("quit", 1);
    pages.command("files", 1);
    let current = pages.subscription().unwrap();
    pages.apply(rows(previous, 0, &["late"]));
    let mut loading = rows(current, 0, &[]);
    loading.output.display.as_mut().unwrap().loading = true;
    pages.apply(loading);
    let mut frame = Frame {
        width: 80,
        height: 24,
        ..Default::default()
    };
    assert!(pages.render(&mut frame, None, &mut Statuslines::default(), true));
    let text: String = frame
        .rows
        .iter()
        .flat_map(|row| &row.spans)
        .map(|span| span.text.as_str())
        .collect();
    assert!(text.contains("cached"));
    assert!(!text.contains("late"));
}

#[test]
fn moving_and_copying_a_page_preserve_its_inactive_tabs_and_their_selection() {
    let mut pages = Pages::default();
    pages.open("files", Value::Null);
    pages.open("git-history", Value::Null);
    let history = pages.active_page_id().unwrap();
    let origin = pages.subscription().unwrap();
    pages.apply(rows(origin, 0, &["commit"]));
    pages.switch_page(
        "git",
        "history",
        "changes",
        "git",
        &Value::Null,
        Some(&PageNavigationSource {
            kind: "git-history".into(),
            tab_kind: "git-history".into(),
        }),
    );

    let mut positions = pages.stack_positions();
    let parent = positions.remove(0);
    let copy = pages.clone_stack_position(&parent);
    let mut resources = PageResources::default();
    pages.take_resources(&mut resources);
    pages.set_stack_positions(positions, false, &mut resources);
    let mut destination = pages.sibling();
    destination.set_stack_positions(vec![parent, copy], false, &mut resources);

    let positions = destination.stack_positions();
    let moved_tab = &positions[0].inactive_tabs[0];
    let copied_tab = &positions[1].inactive_tabs[0];
    assert_eq!(moved_tab.stack[0].page_id, history);
    assert_eq!(copied_tab.parent, Some(positions[1].page_id));
    assert_ne!(copied_tab.stack[0].page_id, history);
    assert_eq!(copied_tab.stack[0].model_id(), history);
    assert_eq!(
        copied_tab.stack[0].selection.primary.as_deref(),
        Some("commit")
    );
    assert!(destination.covers(history));
}

#[test]
fn returning_to_a_restored_tab_recovers_its_child_page_and_return_point() {
    let mut pages = Pages::default();
    pages.open("files", json!({}));
    let files = pages.active_page_id().unwrap();
    pages.open("git-history", json!({}));
    let history = pages.active_page_id().unwrap();
    pages.open("git-commit-files", json!({"commit": "abc"}));
    let commit_files = pages.active_page_id().unwrap();
    pages.apply(rows(pages.subscription().unwrap(), 0, &["file:note.txt"]));

    let switch = |current: &str, tab_kind: &str, source: &str, target: &str, kind: &str| {
        HostRequest::Navigate {
            navigation: Navigation::Page {
                group: "git".into(),
                current: current.into(),
                page: target.into(),
                kind: kind.into(),
                argument: json!({}),
                source: Some(PageNavigationSource {
                    kind: source.into(),
                    tab_kind: tab_kind.into(),
                }),
            },
        }
    };
    assert!(pages.request(
        &switch(
            "history",
            "git-history",
            "git-commit-files",
            "changes",
            "git"
        ),
        1
    ));
    assert_eq!(pages.scope(), Some("git"));
    let saved = serde_json::to_value(pages.snapshot()).unwrap();
    let mut restored = Pages::default();
    restored.restore(serde_json::from_value(saved).unwrap());
    restored.take_requests();

    assert!(restored.request(
        &switch("changes", "git", "git", "history", "git-history"),
        1
    ));
    assert!(restored.take_requests().into_iter().any(|message| matches!(
        message,
        ClientMessage::Resource {
            request: ResourceRequest::Subscribe {
                page_id, input, ..
            }
        } if page_id == commit_files && input.selection.primary.as_deref() == Some("file:note.txt")
    )));
    assert!(restored.command("q", 1));
    assert_eq!(restored.active_page_id(), Some(history));
    assert!(restored.command("q", 1));
    assert_eq!(restored.active_page_id(), Some(files));
}

fn publish_preview(pages: &mut Pages, preview: HostRequest) {
    let mut update = rows(pages.subscription().unwrap(), 0, &["file"]);
    update.output.requests.push(preview);
    pages.apply(update);
}

fn render_preview(pages: &mut Pages) -> Frame {
    let mut frame = Frame {
        width: 60,
        height: 8,
        ..Frame::default()
    };
    assert!(pages.render(&mut frame, None, &mut Statuslines::default(), true));
    frame
}

fn filterable_page(kind: &str, names: &[&str]) -> Pages {
    let mut pages = Pages::default();
    pages.resize(80, 24);
    pages.open(kind, Value::Null);
    pages.apply(rows(pages.subscription().unwrap(), 0, names));
    pages.take_requests();
    pages
}

fn request_filter(pages: &mut Pages, text: Option<&str>) -> u64 {
    let filter = text.map(|text| PageFilter {
        kind: FilterKind::Plain,
        text: text.into(),
    });
    pages.filter(filter.as_ref());
    let requests = pages.take_requests();
    let [
        ClientMessage::Resource {
            request:
                ResourceRequest::Update {
                    subscription_id,
                    event: ResourceEvent::FilterChanged,
                    input,
                },
        },
    ] = requests.as_slice()
    else {
        panic!(
            "{:?} should send a filter update on its subscription",
            pages.scope()
        );
    };
    assert_eq!(Some(*subscription_id), pages.subscription());
    assert_eq!(input.filter, filter);
    input.generation
}

fn assert_filter_projection(
    pages: &mut Pages,
    primary: Option<&str>,
    visible: &[&str],
    hidden: &[&str],
    pending: bool,
) {
    let snapshot = pages.snapshot();
    assert_eq!(snapshot.stack[0].selection.primary.as_deref(), primary);
    let rendered = render_preview(pages)
        .rows
        .into_iter()
        .flat_map(|row| row.spans)
        .map(|span| span.text)
        .collect::<String>();
    for &name in visible {
        assert!(
            rendered.contains(name),
            "{:?} should show {name}",
            pages.scope()
        );
    }
    for &name in hidden {
        assert!(
            !rendered.contains(name),
            "{:?} should hide {name}",
            pages.scope()
        );
    }
    assert_eq!(
        rendered.contains("Filtering…"),
        pending,
        "{:?}",
        pages.scope()
    );
}

#[test]
fn a_list_keeps_its_previous_rows_with_filtering_visible_until_the_current_filter_settles() {
    for kind in ["files", "git", "git-sidebar"] {
        let original = ["original.txt", "older.txt", "current.txt"];
        let mut pages = filterable_page(kind, &original);
        let id = pages.subscription().unwrap();

        let older = request_filter(&mut pages, Some("older"));
        assert_filter_projection(&mut pages, Some("original.txt"), &original, &[], true);
        let current = request_filter(&mut pages, Some("current"));
        pages.apply(rows(id, older, &["older.txt"]));
        let mut partial = rows(id, current, &["current.txt"]);
        let display = partial.output.display.as_mut().unwrap();
        display.loading = true;
        let entry = PageCacheEntry {
            page_id: pages.active_page_id().unwrap(),
            key: PageCacheKey::Rows,
            revision: 1,
        };
        partial.cache.rows = Some(zess_protocol::resource::CachedRows {
            entry: entry.clone(),
            data: Some(std::mem::take(&mut display.rows)),
        });
        pages.apply(partial);
        assert_filter_projection(&mut pages, Some("original.txt"), &original, &[], true);
        pages.update(ResourceEvent::ModeChanged);
        pages.update(ResourceEvent::Register);
        let requests = pages.take_requests();
        let [
            ClientMessage::Resource {
                request:
                    ResourceRequest::Update {
                        event: ResourceEvent::ModeChanged,
                        input,
                        ..
                    },
            },
            ClientMessage::Resource {
                request:
                    ResourceRequest::Update {
                        event: ResourceEvent::Register,
                        input: register,
                        ..
                    },
            },
        ] = requests.as_slice()
        else {
            panic!("{kind} should publish the mode and register on its subscription");
        };
        assert!(input.generation > current);
        assert_eq!(register.generation, input.generation);
        pages.apply(rows(id, current, &["superseded.txt"]));
        assert_filter_projection(
            &mut pages,
            Some("original.txt"),
            &original,
            &["superseded.txt"],
            true,
        );

        let mut complete = rows(id, input.generation, &["current.txt"]);
        complete.output.display.as_mut().unwrap().rows.clear();
        complete.cache.rows = Some(zess_protocol::resource::CachedRows { entry, data: None });
        pages.apply(complete);
        pages.apply(rows(id, older, &["older.txt"]));
        assert_filter_projection(
            &mut pages,
            Some("current.txt"),
            &["current.txt"],
            &["original.txt", "older.txt"],
            false,
        );
    }
}

#[test]
fn a_settled_empty_filter_clears_the_previous_rows_and_selection() {
    for kind in ["files", "git", "git-sidebar"] {
        let mut pages = filterable_page(kind, &["current.txt"]);
        let id = pages.subscription().unwrap();
        let empty = request_filter(&mut pages, Some("missing"));
        pages.apply(rows(id, empty, &[]));
        assert_filter_projection(&mut pages, None, &[], &["current.txt"], false);
    }
}

#[test]
fn cancelling_the_filter_ignores_a_late_draft_result() {
    for kind in ["files", "git", "git-sidebar"] {
        let mut pages = filterable_page(kind, &["original.txt", "old.txt"]);
        let id = pages.subscription().unwrap();
        let draft = request_filter(&mut pages, Some("draft"));
        let restored = request_filter(&mut pages, None);
        pages.apply(rows(id, restored, &["original.txt", "new.txt"]));
        pages.apply(rows(id, draft, &["draft.txt"]));
        assert_filter_projection(
            &mut pages,
            Some("original.txt"),
            &["original.txt", "new.txt"],
            &["old.txt", "draft.txt"],
            false,
        );
    }
}

#[test]
fn a_failed_filter_keeps_the_previous_rows_and_reports_an_error() {
    for kind in ["files", "git", "git-sidebar"] {
        let mut pages = filterable_page(kind, &["original.txt", "new.txt"]);
        let id = pages.subscription().unwrap();
        let failing = request_filter(&mut pages, Some("failure"));
        let mut failed = rows(id, failing, &[]);
        failed.output = PluginOutput {
            requests: vec![HostRequest::Error {
                error: zess_error::ErrorReport::message("filter failed"),
            }],
            ..PluginOutput::default()
        };
        let publication = pages.apply(failed);
        assert!(matches!(
            publication.requests.as_slice(),
            [HostRequest::Error { .. }]
        ));
        assert_filter_projection(
            &mut pages,
            Some("original.txt"),
            &["original.txt", "new.txt"],
            &[],
            false,
        );
    }
}

#[test]
fn settled_empty_find_rows_clear_the_preview_after_a_superseded_clear() {
    use zess_protocol::resource::PageMetadata;

    let mut pages = Pages::default();
    pages.resize(60, 8);
    pages.command("files", 1);
    let id = pages.subscription().unwrap();
    publish_preview(
        &mut pages,
        HostRequest::PreviewGroup {
            panes: vec![PreviewPane::Surface {
                id: "main".into(),
                path: "file".into(),
                header: String::new(),
                loading: false,
                content: PreviewContent::Text {
                    text: "original preview".into(),
                },
            }],
            layout: PreviewLayout::Rows,
            focus: false,
        },
    );
    pages.take_requests();
    pages.prompt_changed("find", "m".into(), FilterKind::Plain);
    pages.prompt_changed("find", "missing".into(), FilterKind::Plain);
    let requests = pages.take_requests();
    let generations = requests
        .iter()
        .filter_map(|message| match message {
            ClientMessage::Resource {
                request: ResourceRequest::Update { input, .. },
            } => Some(input.generation),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [old, current] = generations[..] else {
        panic!("expected two find updates");
    };
    let rendered = |pages: &mut Pages| {
        render_preview(pages)
            .rows
            .into_iter()
            .flat_map(|row| row.spans)
            .map(|span| span.text)
            .collect::<String>()
    };

    let mut superseded = rows(id, old, &[]);
    superseded.output.requests.push(HostRequest::PreviewGroup {
        panes: Vec::new(),
        layout: PreviewLayout::Rows,
        focus: false,
    });
    pages.apply(superseded);
    assert!(rendered(&mut pages).contains("original preview"));

    let mut loading = rows(id, current, &[]);
    loading.metadata = Some(PageMetadata {
        view_id: 12,
        buffer_id: 7,
        options: json!({}),
        item_filter_domain: ItemFilterDomain::default(),
        cache_policy: PageCachePolicy::FileTree,
    });
    loading.output.display.as_mut().unwrap().loading = true;
    pages.apply(loading);
    assert!(rendered(&mut pages).contains("original preview"));

    pages.apply(rows(id, current, &[]));
    let empty = rendered(&mut pages);
    assert!(!empty.contains("original preview"));
    assert!(empty.contains('│'));
}

#[test]
fn text_preview_rendering_and_hit_testing_follow_view_options() {
    use zess_protocol::editor_events::{Cursor, EditorSelection};

    for (options, expected_gutter) in [
        (json!({"gutter": false, "header-style": "keyword"}), None),
        (
            json!({"gutter-left-padding": 4, "header-style": "keyword"}),
            Some("    1 "),
        ),
    ] {
        let mut pages = Pages::default();
        pages.resize(60, 8);
        pages.command("files", 1);
        publish_preview(
            &mut pages,
            HostRequest::PreviewGroup {
                panes: vec![PreviewPane::View {
                    id: "file".into(),
                    path: "file.txt".into(),
                    header: "File".into(),
                    loading: false,
                    content: PreviewContent::Text {
                        text: "abcdef\nsecond\n".into(),
                    },
                    key_scope: None,
                }],
                layout: PreviewLayout::Rows,
                focus: true,
            },
        );
        let config = StatusConfig {
            view_options: [("preview".into(), options)].into(),
            ..Default::default()
        };
        let mut frame = Frame {
            width: 60,
            height: 8,
            ..Default::default()
        };
        assert!(pages.render(&mut frame, Some(&config), &mut Statuslines::default(), true));
        assert!(
            frame.rows[0]
                .spans
                .iter()
                .any(|span| { span.text.trim_end() == "File" && span.style == "keyword" })
        );
        assert_eq!(
            frame.rows[1]
                .spans
                .iter()
                .find(|span| span.style == "linenr.current")
                .map(|span| span.text.as_str()),
            expected_gutter
        );
        let body_x = 30
            + u16::try_from(expected_gutter.map_or(0, str::len))
                .expect("the fixture gutter fits the terminal width");
        assert_eq!(frame.cursor, Some((body_x, 1)));
        assert!(matches!(
            pages.mouse(
                &MouseEvent {
                    kind: MouseKind::Press,
                    column: body_x + 2,
                    row: 1,
                },
                3,
            ),
            Some(PageMouseHit::Handled)
        ));
        assert_eq!(
            pages.event_selection(),
            Some(EditorSelection::Text {
                cursors: vec![Cursor {
                    row: 0,
                    column: 2,
                    anchor_row: 0,
                    anchor_column: 2,
                }],
            })
        );
    }
}

#[test]
fn passive_file_previews_wrap_at_the_pane_edge_without_a_gutter() {
    use zess_protocol::resource::PageMetadata;

    let text = "1234567890".repeat(10);
    for (options, wrap) in [(Value::Null, true), (json!({"preview-wrap": false}), false)] {
        let mut pages = Pages::default();
        pages.resize(60, 8);
        pages.command("files", 1);
        let mut update = rows(pages.subscription().unwrap(), 0, &["note.txt"]);
        update.metadata = Some(PageMetadata {
            item_filter_domain: ItemFilterDomain::default(),
            cache_policy: zess_plugin::PageCachePolicy::FileTree,
            view_id: 12,
            buffer_id: 7,
            options,
        });
        update.output.requests.push(HostRequest::PreviewGroup {
            panes: vec![PreviewPane::Surface {
                id: "main".into(),
                path: "note.txt".into(),
                header: String::new(),
                loading: false,
                content: PreviewContent::Text { text: text.clone() },
            }],
            layout: PreviewLayout::Rows,
            focus: false,
        });
        pages.apply(update);
        let frame = render_preview(&mut pages);
        assert_eq!(frame.cursor, None);
        for (index, row) in frame.rows.iter().enumerate() {
            let divider = row
                .spans
                .iter()
                .position(|span| span.style == "window")
                .unwrap();
            let preview = &row.spans[divider + 1..];
            let line: String = preview.iter().map(|span| span.text.as_str()).collect();
            let expected = match index {
                0 => &text[..30],
                1 if wrap => &text[30..60],
                2 if wrap => &text[60..90],
                3 if wrap => &text[90..],
                _ => "",
            };
            assert_eq!(line.trim_end(), expected);
            assert!(preview.iter().all(|span| span.style.is_empty()));
        }
    }
}

#[test]
fn opening_a_snapshot_preview_uses_its_cursor_line() {
    let mut pages = Pages::default();
    pages.resize(80, 24);
    pages.open("git-commit-files", json!({}));
    publish_preview(
        &mut pages,
        HostRequest::Preview {
            path: "historical.txt".into(),
            content: PreviewContent::Snapshot {
                snapshot: FileSnapshot {
                    id: SnapshotId {
                        repository: "repo".into(),
                        commit: "revision".into(),
                        path: "archive/historical.txt".into(),
                        blob: "blob".into(),
                    },
                    text: "start\nsecond\nthird\n".into(),
                },
            },
            focus: true,
        },
    );
    pages.take_requests();
    pages
        .text_command("move-down", 2, zess_text::Registers::default())
        .unwrap()
        .unwrap();
    assert!(pages.command("preview.open-source", 1));
    assert!(matches!(
        pages.take_requests().as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::Update {
                event: ResourceEvent::CommitSource {
                    commit, path, line: 2, fullscreen: false,
                },
                ..
            }
        }] if commit == "revision" && path == "archive/historical.txt"
    ));
}

fn git_preview(id: u64, revision: Option<u64>) -> ResourceUpdate {
    let mut update = rows(id, 0, &["file"]);
    update.patch_revision = revision;
    update.output.requests.push(HostRequest::PreviewGroup {
        panes: vec![PreviewPane::View {
            id: "unstaged".into(),
            path: "file".into(),
            header: String::new(),
            loading: false,
            key_scope: None,
            content: PreviewContent::GitDiff {
                diff: GitDiff {
                    commit_parent: None,
                    source: DiffSource::Changes {
                        side: DiffSide::Unstaged,
                    },
                    files: vec![FileDiff {
                        target: DiffTarget {
                            path: "file".into(),
                            original_path: None,
                        },
                        raw: "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-before\n+after\n".into(),
                        rendered: None,
                    }],
                },
            },
        }],
        layout: PreviewLayout::Columns,
        focus: true,
    });
    update
}

#[test]
fn the_diff_source_preview_uses_the_configured_gutter() {
    let mut pages = Pages::default();
    pages.resize(60, 8);
    pages.command("git", 1);
    pages.apply(git_preview(pages.subscription().unwrap(), None));

    for (options, expected) in [
        (json!({"gutter": false}), "  before"),
        (json!({"gutter-left-padding": 4}), "      1 before"),
    ] {
        let config = StatusConfig {
            view_options: [("diff".into(), options)].into(),
            ..Default::default()
        };
        let mut frame = Frame {
            width: 60,
            height: 8,
            ..Default::default()
        };
        assert!(pages.render(&mut frame, Some(&config), &mut Statuslines::default(), true));
        let row = frame
            .rows
            .iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .find(|row| row.contains(" before"))
            .unwrap();
        let body = row.split_once('│').unwrap().1;
        assert_eq!(
            body.strip_prefix('▏')
                .unwrap()
                .strip_suffix('▕')
                .unwrap()
                .trim_end(),
            expected
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum GitPreviewEvent {
    Reconnect,
    Reopen,
    Split,
    CurrentPreview,
    RetiredPreview,
    PendingPreview,
    PreviewWithoutPatch,
    Message,
}

#[hegel::test(derandomize = true)]
fn staging_requires_a_preview_published_by_the_live_subscription(tc: TestCase) {
    use GitPreviewEvent::*;

    let events = tc.draw(
        gs::vecs(gs::sampled_from(vec![
            Reconnect,
            Reopen,
            Split,
            CurrentPreview,
            RetiredPreview,
            PendingPreview,
            PreviewWithoutPatch,
            Message,
        ]))
        .max_size(24),
    );
    let mut pages = Pages::default();
    pages.resize(80, 24);
    pages.command("git", 1);
    let mut id = pages.subscription().unwrap();
    pages.apply(git_preview(id, Some(1)));

    let mut retired = None;
    let mut patch_available = true;
    for event in events {
        tc.note(&format!("{event:?}"));
        match event {
            Reconnect | Reopen | Split => {
                match event {
                    Reconnect => pages.reconnect(),
                    Reopen => {
                        if matches!(pages.kind(), Some("diff" | "diff-text")) {
                            assert!(pages.command("quit", 1));
                            assert_eq!(pages.scope(), Some("git"));
                            assert_eq!(pages.subscription(), Some(id));
                            if !patch_available {
                                assert!(pages.command("diff.apply-selection", 1));
                                assert!(pages.take_actions().is_empty());
                            }
                        }
                        assert!(pages.command("quit", 1));
                        assert!(pages.subscription().is_none());
                        assert!(pages.command("git", 1));
                    }
                    Split => pages = pages.split().unwrap(),
                    _ => unreachable!(),
                }
                retired = Some(id);
                id = pages.subscription().unwrap();
                assert_ne!(Some(id), retired);
                patch_available = false;
                assert!(
                    render_preview(&mut pages)
                        .rows
                        .iter()
                        .any(|row| { row.spans.iter().any(|span| span.text.contains("after")) })
                );
            }
            CurrentPreview => {
                pages.apply(git_preview(id, Some(1)));
                patch_available = true;
            }
            RetiredPreview => {
                if let Some(retired) = retired {
                    pages.apply(git_preview(retired, Some(1)));
                }
            }
            PendingPreview | Message => {
                let mut update = rows(id, 0, &["file"]);
                update.output.requests.push(match event {
                    PendingPreview => {
                        patch_available = false;
                        HostRequest::PreviewPending
                    }
                    _ => HostRequest::Message {
                        text: "Done".into(),
                    },
                });
                pages.apply(update);
            }
            PreviewWithoutPatch => {
                pages.apply(git_preview(id, None));
                patch_available = false;
            }
        }
        assert!(pages.command("diff.apply-selection", 1));
        let actions = pages.take_actions();
        if patch_available {
            assert!(matches!(
                actions.as_slice(),
                [CommandAction::ApplyPagePatch {
                    subscription_id, request,
                }] if *subscription_id == id && request.revision == 1
            ));
        } else {
            assert!(actions.is_empty(), "emitted a patch from an old preview");
        }
    }
}

#[test]
fn returning_to_the_page_preserves_focus_when_the_preview_refreshes() {
    let mut pages = Pages::default();
    pages.resize(80, 24);
    pages.command("files", 1);
    let preview = |text: &str| HostRequest::Preview {
        path: "file".into(),
        content: PreviewContent::Text { text: text.into() },
        focus: true,
    };
    publish_preview(&mut pages, preview("initial"));
    assert_eq!(pages.scope(), Some("preview"));
    pages.command("preview.return", 1);
    publish_preview(&mut pages, preview("refreshed"));
    assert_eq!(pages.scope(), Some("files"));
    pages.command("preview.focus", 1);
    assert_eq!(pages.preview_text().unwrap().0.text(), "refreshed");

    pages.command("preview.return", 1);
    pages.take_requests();
    pages.resize(100, 24);
    let requests = pages.take_requests();
    let [
        ClientMessage::Resource {
            request:
                ResourceRequest::Update {
                    subscription_id,
                    input,
                    event: ResourceEvent::Resize,
                },
        },
    ] = requests.as_slice()
    else {
        panic!("expected a resize update");
    };
    let mut update = rows(*subscription_id, input.generation, &["file"]);
    update.output.requests.push(preview("resized"));
    pages.apply(update);
    assert_eq!(pages.scope(), Some("files"));
    pages.command("preview.focus", 1);
    assert_eq!(pages.preview_text().unwrap().0.text(), "resized");
}

#[test]
fn late_results_for_a_closed_page_release_its_fullscreen_document() {
    let mut pages = Pages::default();
    pages.command("files", 1);
    let previous = pages.subscription().unwrap();
    pages.command("quit", 1);
    pages.command("files", 1);
    let current = pages.subscription().unwrap();
    assert_ne!(current, previous);

    let mut update = rows(previous, 0, &["file"]);
    update.output.requests.push(HostRequest::MiniBuffer {
        purpose: "rename".into(),
        text: "file".into(),
        mode: zess_plugin::MiniBufferMode::Text,
        key_scope: None,
        confirmation: None,
    });
    update.document = Some(PageDocument {
        buffer_id: 8,
        line: 0,
        fullscreen: true,
        live_diff: None,
    });
    let publication = pages.apply(update);

    assert!(publication.requests.is_empty());
    assert!(publication.document.is_none());
    assert_eq!(pages.subscription(), Some(current));
    assert!(matches!(
        pages.take_actions().as_slice(),
        [CommandAction::ClosePageDocument {
            buffer_id: 8,
            force: false,
        }]
    ));
}

#[test]
fn source_navigation_tracks_its_target_across_local_interaction() {
    let mut pages = Pages::default();
    pages.resize(80, 24);
    pages.command("git", 1);
    let mut update = rows(pages.subscription().unwrap(), 0, &["file", "second"]);
    update.output.requests.push(HostRequest::Preview {
        path: "file".into(),
        content: PreviewContent::Diff {
            text:
                "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-before\n+after\n"
                    .into(),
        },
        focus: true,
    });
    pages.apply(update);
    assert_eq!(pages.scope(), Some("diff"));
    pages.take_requests();

    let request_source = |pages: &mut Pages, buffer_id, fullscreen: bool| {
        let command = if fullscreen {
            "diff.edit-source"
        } else {
            "preview.open-source"
        };
        assert!(pages.command(command, 1));
        let requests = pages.take_requests();
        let [
            ClientMessage::Resource {
                request:
                    ResourceRequest::Update {
                        subscription_id,
                        input,
                        event:
                            ResourceEvent::OpenSource {
                                fullscreen: requested,
                                ..
                            },
                    },
            },
        ] = requests.as_slice()
        else {
            panic!("expected a source request");
        };
        assert_eq!(*requested, fullscreen);
        ResourceUpdate {
            cache: zess_protocol::resource::ResourceCacheUpdate::default(),
            kind: ResourceUpdateKind::SourceNavigation,
            subscription_id: *subscription_id,
            generation: input.generation,
            document_scoped: false,
            metadata: None,
            document: Some(PageDocument {
                buffer_id,
                line: 0,
                fullscreen,
                live_diff: None,
            }),
            patch_revision: None,
            output: PluginOutput::default(),
        }
    };

    let response = request_source(&mut pages, 8, true);
    assert!(pages.command("preview.return", 1));
    assert!(pages.apply(response).document.is_none());
    assert_eq!(pages.scope(), Some("git"));
    assert!(matches!(
        pages.take_actions().as_slice(),
        [CommandAction::ClosePageDocument {
            buffer_id: 8,
            force: false,
        }]
    ));

    assert!(pages.command("preview.focus", 1));
    let response = request_source(&mut pages, 9, true);
    pages.resize(100, 30);
    assert_eq!(pages.apply(response).document.unwrap().buffer_id, 9);
    assert!(pages.take_actions().is_empty());

    pages.take_requests();
    let response = request_source(&mut pages, 10, false);
    assert!(pages.command("preview.return", 1));
    assert!(pages.command("data.move-down", 1));
    assert!(pages.apply(response).document.is_none());
    assert!(pages.take_actions().is_empty());
}

#[test]
fn a_sibling_git_publication_discards_source_navigation_for_the_removed_item() {
    use zess_git::{
        GitEntry, GitLineCountPhase, GitStatusRevision, GitWorktreeSnapshot, GitWorktreeUpdate,
        WorktreeEntryStatus,
    };
    use zess_plugin::GitFilePage;

    let mut pages = Pages::default();
    pages.set_workspace("/repo".into());
    pages.resize(100, 24);
    pages.open("git-sidebar", Value::Null);
    let sidebar = pages.subscription().unwrap();
    let snapshot = |paths: &[&str]| {
        GitWorktreeUpdate::Snapshot(GitWorktreeSnapshot {
            worktree: "/repo".into(),
            workspace: "/repo".into(),
            scan: GitStatusRevision::next(),
            entries: paths
                .iter()
                .map(|path| GitEntry {
                    path: (*path).into(),
                    original_path: None,
                    status: WorktreeEntryStatus::Untracked,
                    line_stats: None,
                })
                .collect(),
            line_counts: GitLineCountPhase::Complete,
            path_warning: None,
        })
    };
    let mut initial = rows(sidebar, 0, &["file:a", "file:b"]);
    initial.metadata = Some(git_file_metadata(GitFilePage::Sidebar));
    initial.output.git_worktree = Some(snapshot(&["a", "b"]));
    initial.output.requests.push(HostRequest::Preview {
        path: "a".into(),
        content: PreviewContent::Diff {
            text: "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-before\n+after\n".into(),
        },
        focus: true,
    });
    pages.apply(initial);
    assert_eq!(pages.primary_item(), Some("file:a"));
    pages.take_requests();
    assert!(pages.command("diff.edit-source", 1));
    let requests = pages.take_requests();
    let [
        ClientMessage::Resource {
            request:
                ResourceRequest::Update {
                    input,
                    event:
                        ResourceEvent::OpenSource {
                            fullscreen: true, ..
                        },
                    ..
                },
        },
    ] = requests.as_slice()
    else {
        panic!("expected a source request for the selected Git row");
    };
    assert_eq!(input.selection.primary.as_deref(), Some("file:a"));

    let mut sibling = pages.split().unwrap();
    let mut current = rows(sibling.subscription().unwrap(), 0, &[]);
    current.output.git_worktree = Some(snapshot(&["b"]));
    sibling.apply(current);
    pages.refresh_git_files();
    assert_eq!(pages.primary_item(), Some("file:b"));

    let reply = pages.apply(ResourceUpdate {
        cache: zess_protocol::resource::ResourceCacheUpdate::default(),
        kind: ResourceUpdateKind::SourceNavigation,
        subscription_id: sidebar,
        generation: input.generation,
        document_scoped: false,
        metadata: None,
        document: Some(PageDocument {
            buffer_id: 57,
            line: 0,
            fullscreen: true,
            live_diff: None,
        }),
        patch_revision: None,
        output: PluginOutput::default(),
    });
    assert!(reply.document.is_none());
    assert_eq!(pages.primary_item(), Some("file:b"));
    assert!(matches!(
        pages.take_actions().as_slice(),
        [CommandAction::ClosePageDocument {
            buffer_id: 57,
            force: false
        }]
    ));
}

#[test]
fn a_plugin_named_git_keeps_its_rows_when_the_worktree_replica_is_loaded() {
    use zess_git::{GitLineCountPhase, GitStatusRevision, GitWorktreeSnapshot, GitWorktreeUpdate};

    let mut pages = Pages::default();
    pages.set_workspace("/repo".into());
    pages.open("git", Value::Null);
    let mut update = rows(pages.subscription().unwrap(), 0, &["custom-row"]);
    let mut metadata = git_file_metadata(zess_plugin::GitFilePage::Changes);
    metadata.cache_policy = PageCachePolicy::Rows;
    metadata.item_filter_domain = ItemFilterDomain::Text;
    update.metadata = Some(metadata);
    update.output.git_worktree = Some(GitWorktreeUpdate::Snapshot(GitWorktreeSnapshot {
        worktree: "/repo".into(),
        workspace: "/repo".into(),
        scan: GitStatusRevision::next(),
        entries: Vec::new(),
        line_counts: GitLineCountPhase::Complete,
        path_warning: None,
    }));

    pages.apply(update);

    assert_eq!(pages.primary_item(), Some("custom-row"));
    assert_eq!(pages.stack.last().unwrap().display.rows[0].id, "custom-row");
    assert!(pages.git_items().is_some());
}

#[test]
fn refreshing_a_text_preview_preserves_the_dragged_selection() {
    use zess_protocol::editor_events::{Cursor, EditorSelection};

    let mut pages = Pages::default();
    pages.resize(60, 8);
    pages.command("files", 1);
    let preview = |text: &str| HostRequest::Preview {
        path: "file.txt".into(),
        content: PreviewContent::Text { text: text.into() },
        focus: true,
    };
    publish_preview(&mut pages, preview("one\n界abc\n"));
    let (body_x, body_y) = render_preview(&mut pages).cursor.unwrap();
    pages.mouse(
        &MouseEvent {
            kind: MouseKind::Press,
            column: body_x + 2,
            row: body_y + 1,
        },
        3,
    );
    pages.mouse(
        &MouseEvent {
            kind: MouseKind::Drag,
            column: body_x + 4,
            row: body_y + 1,
        },
        3,
    );
    pages.mouse(
        &MouseEvent {
            kind: MouseKind::Release,
            column: body_x + 4,
            row: body_y + 1,
        },
        3,
    );

    let selected = Some(EditorSelection::Text {
        cursors: vec![Cursor {
            row: 1,
            column: 3,
            anchor_row: 1,
            anchor_column: 1,
        }],
    });
    assert_eq!(pages.event_selection(), selected);
    publish_preview(&mut pages, preview("changed first line\n界abc\n"));
    assert_eq!(pages.event_selection(), selected);
}

#[test]
fn restoring_a_preview_waits_for_its_content_before_scrolling() {
    use zess_plugin::{PreviewLayout, PreviewPane};

    let mut pages = Pages::default();
    pages.resize(60, 8);
    pages.command("files", 1);
    let mut text = String::new();
    for n in 0..30 {
        writeln!(text, "preview line {n}").unwrap();
    }
    let preview = |loading: bool| HostRequest::PreviewGroup {
        panes: vec![PreviewPane::View {
            id: "file".into(),
            path: "file.txt".into(),
            header: "File".into(),
            loading,
            content: PreviewContent::Text {
                text: if loading { String::new() } else { text.clone() },
            },
            key_scope: None,
        }],
        focus: false,
        layout: PreviewLayout::Rows,
    };
    publish_preview(&mut pages, preview(false));
    let frame = render_preview(&mut pages);
    pages.mouse(
        &MouseEvent {
            kind: MouseKind::ScrollDown,
            column: frame.width - 1,
            row: 2,
        },
        9,
    );
    let workspace = pages.snapshot();
    assert_eq!(workspace.stack[0].preview.as_ref().unwrap().scroll, 9);
    assert_eq!(pages.scope(), Some("files"));

    pages.restore(workspace);
    publish_preview(&mut pages, preview(true));
    render_preview(&mut pages);
    publish_preview(&mut pages, preview(false));
    let frame = render_preview(&mut pages);
    assert!(
        frame.rows[1]
            .spans
            .iter()
            .any(|span| span.text.contains("preview line 9"))
    );
    assert_eq!(
        pages.snapshot().stack[0].preview.as_ref().unwrap().scroll,
        9
    );
}
