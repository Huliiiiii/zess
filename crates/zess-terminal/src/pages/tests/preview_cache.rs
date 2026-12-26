use zess_protocol::resource::{CachedPreview, PreviewProjection};

use super::*;

fn preview_entry(pages: &Pages, primary: &str, revision: u64) -> PageCacheEntry {
    PageCacheEntry {
        page_id: pages.active_page_id().unwrap(),
        key: PageCacheKey::Preview {
            primary: primary.into(),
            width: 50,
            height: 23,
        },
        revision,
    }
}

fn publish(
    pages: &mut Pages,
    subscription_id: u64,
    generation: u64,
    entry: &PageCacheEntry,
    data: PreviewProjection,
    focus: bool,
) {
    let mut update = rows(subscription_id, generation, &["file:a", "file:b"]);
    let PageCacheKey::Preview { primary, .. } = &entry.key else {
        unreachable!();
    };
    update.output.selection = Some(ItemSelection {
        primary: Some(primary.clone()),
        selected: vec![primary.clone()],
        anchor: Some(primary.clone()),
    });
    update.cache.preview = Some(CachedPreview {
        entry: entry.clone(),
        data: Some(data),
        focus,
        request_index: 0,
    });
    pages.apply(update);
}

fn diff(commit: &str, path: &str, label: &str) -> PreviewProjection {
    let pane = PreviewPane::View {
        id: "main".into(),
        path: path.into(),
        header: String::new(),
        loading: false,
        key_scope: None,
        content: PreviewContent::GitDiff {
            diff: GitDiff {
                commit_parent: None,
                source: DiffSource::Commit {
                    commit: commit.into(),
                },
                files: vec![FileDiff {
                    target: DiffTarget {
                        path: path.into(),
                        original_path: None,
                    },
                    raw: format!(
                        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-before\n+{label}\n"
                    ),
                    rendered: None,
                }],
            },
        },
    };
    PreviewProjection {
        panes: vec![pane],
        layout: PreviewLayout::Rows,
    }
}

fn select(pages: &mut Pages, command: &str, primary: &str) -> (u64, u64) {
    assert!(pages.command(command, 1));
    let requests = pages.take_requests();
    let [
        ClientMessage::Resource {
            request:
                ResourceRequest::Update {
                    subscription_id,
                    input,
                    event: ResourceEvent::Select { .. },
                },
        },
    ] = requests.as_slice()
    else {
        panic!("selection must publish interest in the current preview");
    };
    assert_eq!(input.selection.primary.as_deref(), Some(primary));
    (*subscription_id, input.generation)
}

fn rendered(pages: &mut Pages) -> String {
    let mut frame = Frame {
        width: 100,
        height: 24,
        ..Default::default()
    };
    assert!(pages.render(&mut frame, None, &mut Statuslines::default(), true));
    frame
        .rows
        .into_iter()
        .flat_map(|row| row.spans)
        .map(|span| span.text)
        .collect()
}

#[test]
fn revisiting_a_commit_file_displays_its_cached_diff_before_confirmation() {
    let mut pages = Pages::default();
    pages.resize(100, 24);
    pages.open("git-commit-files", json!({"commit": "abc"}));
    pages.take_requests();
    let id = pages.subscription().unwrap();
    let a = preview_entry(&pages, "file:a", 1);
    let b = preview_entry(&pages, "file:b", 2);
    publish(&mut pages, id, 0, &a, diff("abc", "a", "A-CONTENT"), true);
    assert!(pages.command("preview.return", 1));
    let (_, b_generation) = select(&mut pages, "data.move-down", "file:b");
    publish(
        &mut pages,
        id,
        b_generation,
        &b,
        diff("abc", "b", "B-CONTENT"),
        false,
    );
    assert!(rendered(&mut pages).contains("B-CONTENT"));

    select(&mut pages, "data.move-up", "file:a");
    let interest = pages.cache_interest();
    assert!(matches!(
        interest,
        Some(ClientMessage::Resource {
            request: ResourceRequest::CacheInterest { entries },
        }) if entries.contains(&a) && entries.contains(&b)
    ));
    publish(
        &mut pages,
        id,
        b_generation,
        &b,
        diff("abc", "b", "LATE-CONTENT"),
        true,
    );
    let text = rendered(&mut pages);
    assert!(text.contains("A-CONTENT"));
    assert!(!text.contains("LATE-CONTENT"));
    assert_eq!(pages.scope(), Some("git-commit-files"));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The timeline advances one preview through two selections, expiry, and late updates so the original deadline and replacement can be checked together."
)]
fn stale_git_preview_expires_on_its_own_deadline_during_navigation() {
    use std::time::Duration;
    use zess_protocol::resource::PageMetadata;

    let mut pages = Pages::default();
    pages.resize(100, 24);
    pages.open("git-commit-files", json!({"commit": "abc"}));
    pages.take_requests();
    let id = pages.subscription().unwrap();
    let a = preview_entry(&pages, "file:a", 1);
    let b = preview_entry(&pages, "file:b", 2);
    let c = preview_entry(&pages, "file:c", 3);
    publish(&mut pages, id, 0, &a, diff("abc", "a", "A-CONTENT"), false);
    let mut initial = rows(id, 0, &["file:a", "file:b", "file:c"]);
    initial.metadata = Some(PageMetadata {
        item_filter_domain: zess_plugin::ItemFilterDomain::default(),
        cache_policy: zess_plugin::PageCachePolicy::Rows,
        view_id: 12,
        buffer_id: 7,
        options: json!({}),
    });
    pages.apply(initial);

    let (_, b_generation) = select(&mut pages, "data.move-down", "file:b");
    let first_move = Instant::now();
    let first_frame = first_move + Duration::from_millis(50);
    let config = StatusConfig {
        builtin_statuslines: ["default".into(), "diff".into()].into(),
        status_formats: [("loading".into(), " GLOBAL".into())].into(),
        view_options: [(
            "diff".into(),
            json!({"status-formats": {"loading": "DIFFWAIT"}}),
        )]
        .into(),
        ..Default::default()
    };
    let mut statuslines = Statuslines::default();
    let render = |pages: &mut Pages, statuslines: &mut Statuslines, config: &StatusConfig, at| {
        statuslines.begin_frame(at);
        let mut frame = Frame {
            width: 100,
            height: 24,
            ..Frame::default()
        };
        assert!(pages.render(&mut frame, Some(config), statuslines, true));
        statuslines.finish_frame();
        frame
    };
    let visible = |frame: &Frame| {
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .map(|span| span.text.as_str())
            .collect::<String>()
    };
    let before = render(&mut pages, &mut statuslines, &config, first_frame);
    assert!(visible(&before).contains("A-CONTENT"));
    assert!(!visible(&before).contains("DIFFWAIT"));
    pages.mouse(
        &MouseEvent {
            kind: MouseKind::Press,
            column: 90,
            row: 1,
        },
        1,
    );
    assert_eq!(pages.scope(), Some("git-commit-files"));
    assert!(pages.command("diff.edit-source", 1));
    assert!(pages.take_actions().is_empty());
    assert!(pages.take_requests().is_empty());
    assert!(statuslines.loading_due(first_move + Duration::from_millis(200)));

    std::thread::sleep(Duration::from_millis(5));
    let (_, c_generation) = select(&mut pages, "data.move-down", "file:c");
    let still_grace = render(&mut pages, &mut statuslines, &config, first_frame);
    assert!(visible(&still_grace).contains("A-CONTENT"));
    assert!(
        still_grace.rows[2].spans.iter().any(|span| {
            span.text.starts_with("file:c") && span.style.starts_with("selection.")
        })
    );
    let after_expiry = first_move + Duration::from_millis(200);
    let expired = render(&mut pages, &mut statuslines, &config, after_expiry);
    let expired_text = visible(&expired);
    assert!(!expired_text.contains("A-CONTENT"));
    assert!(!expired_text.contains("DIFFWAIT"));
    assert_eq!(pages.scope(), Some("git-commit-files"));
    for (before, after) in still_grace.rows.iter().zip(&expired.rows) {
        let left = |row: &zess_ui::FrameRow| {
            row.spans
                .iter()
                .take_while(|span| !span.text.ends_with('│'))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(left(before), left(after));
    }

    let indicator_ready = first_frame + Duration::from_millis(200);
    let waiting = visible(&render(
        &mut pages,
        &mut statuslines,
        &config,
        indicator_ready,
    ));
    assert_eq!(waiting.matches("DIFFWAIT").count(), 1);
    assert!(waiting.contains("│DIFFWAIT"));
    assert!(!waiting.contains("GLOBAL"));
    let mut hidden = config.clone();
    hidden.view_options.get_mut("diff").unwrap()["status-formats"]["loading"] = json!("");
    assert_eq!(
        visible(&render(
            &mut pages,
            &mut statuslines,
            &hidden,
            indicator_ready
        )),
        expired_text
    );

    publish(
        &mut pages,
        id,
        b_generation,
        &b,
        diff("abc", "b", "LATE-CONTENT"),
        true,
    );
    let after_old = render(&mut pages, &mut statuslines, &config, indicator_ready);
    assert_eq!(visible(&after_old), waiting);

    let mut current = rows(id, c_generation, &["file:c", "file:a", "file:b"]);
    current.output.display = None;
    current.cache.preview = Some(CachedPreview {
        entry: c,
        data: Some(diff("abc", "c", "CURRENT-CONTENT")),
        focus: false,
        request_index: 0,
    });
    pages.apply(current);
    let text = visible(&render(
        &mut pages,
        &mut statuslines,
        &config,
        indicator_ready,
    ));
    assert!(text.contains("CURRENT-CONTENT"));
    assert!(!text.contains("DIFFWAIT"));
    assert_eq!(pages.scope(), Some("git-commit-files"));
}

#[test]
fn requesting_a_commit_preview_focuses_the_cached_commit_while_confirmation_is_pending() {
    let mut pages = Pages::default();
    pages.resize(100, 24);
    pages.open("git-history", json!({}));
    pages.take_requests();
    let id = pages.subscription().unwrap();
    let commits = ["aaa1", "bbb2"];
    let first = preview_entry(&pages, commits[0], 1);
    let second = preview_entry(&pages, commits[1], 2);
    let projection = |commit: &str, message: &str, loading| PreviewProjection {
        panes: vec![PreviewPane::View {
            id: "commit-info".into(),
            path: commit.into(),
            header: "Commit".into(),
            loading,
            content: PreviewContent::Rows {
                rows: (!message.is_empty())
                    .then(|| DisplayRow {
                        text: message.into(),
                        ..Default::default()
                    })
                    .into_iter()
                    .collect(),
                column_alignment: zess_ui::ColumnAlignment::default(),
            },
            key_scope: Some("git-history-preview".into()),
        }],
        layout: PreviewLayout::Rows,
    };
    let mut update = rows(id, 0, &commits);
    update.cache.preview = Some(CachedPreview {
        entry: first.clone(),
        data: Some(projection(commits[0], "FIRST COMMIT", false)),
        focus: false,
        request_index: 0,
    });
    pages.apply(update);

    let (_, second_generation) = select(&mut pages, "data.move-down", commits[1]);
    let mut update = rows(id, second_generation, &[commits[1], commits[0]]);
    update.output.display = None;
    update.cache.preview = Some(CachedPreview {
        entry: second,
        data: Some(projection(commits[1], "SECOND COMMIT", false)),
        focus: false,
        request_index: 0,
    });
    pages.apply(update);
    assert!(rendered(&mut pages).contains("SECOND COMMIT"));

    let (_, first_generation) = select(&mut pages, "data.move-up", commits[0]);
    pages.allow_preview_focus("git-history", "preview");
    let mut update = rows(id, first_generation, &commits);
    let PreviewProjection { panes, layout } = projection(commits[0], "", true);
    update.output.requests.push(HostRequest::PreviewGroup {
        panes,
        layout,
        focus: true,
    });
    pages.apply(update);
    assert_eq!(pages.scope(), Some("git-history-preview"));
    assert!(rendered(&mut pages).contains("FIRST COMMIT"));

    let mut update = rows(id, first_generation, &commits);
    update.cache.preview = Some(CachedPreview {
        entry: first,
        data: None,
        focus: false,
        request_index: 0,
    });
    pages.apply(update);
    assert_eq!(pages.scope(), Some("git-history-preview"));
}

#[test]
fn resizing_history_focuses_an_opening_commit_diff_but_respects_return_to_the_list() {
    let mut pages = Pages::default();
    pages.resize(100, 24);
    pages.open("git-history", json!({}));
    let id = pages.subscription().unwrap();
    let commit = "abc123";
    pages.apply(rows(id, 0, &[commit]));
    let publication = |generation, focus| {
        let mut update = rows(id, generation, &[commit]);
        update.output.requests.push(HostRequest::PreviewGroup {
            panes: vec![PreviewPane::View {
                id: "commit-diff".into(),
                path: commit.into(),
                header: String::new(),
                loading: false,
                key_scope: Some("git-commit-preview".into()),
                content: PreviewContent::GitDiff {
                    diff: GitDiff {
                        commit_parent: None,
                        source: DiffSource::Commit { commit: commit.into() },
                        files: vec![FileDiff {
                            target: DiffTarget { path: "note".into(), original_path: None },
                            raw: "diff --git a/note b/note\n--- /dev/null\n+++ b/note\n@@ -0,0 +1 @@\n+initial\n".into(),
                            rendered: None,
                        }],
                    },
                },
            }],
            layout: PreviewLayout::Rows,
            focus,
        });
        update
    };

    pages.allow_preview_focus("git-history", "show-commit-diff");
    pages.resize(110, 24);
    pages.apply(publication(0, true));
    assert_eq!(pages.scope(), Some("git-history"));
    pages.apply(publication(1, false));
    assert_eq!(pages.scope(), Some("git-commit-preview"));

    assert!(pages.command("preview.return", 1));
    assert!(pages.command("data.select-mode", 1));
    pages.resize(100, 24);
    pages.apply(publication(3, false));
    assert_eq!(pages.scope(), Some("git-history"));
    assert_eq!(pages.mode(), Some(ModeId::SELECT));
    assert!(rendered(&mut pages).contains("initial"));
}

#[test]
fn previews_of_the_same_path_in_different_pages_do_not_replace_each_other() {
    let mut left = Pages::default();
    left.resize(100, 24);
    let mut right = left.sibling();
    left.open("git-commit-files", json!({"commit": "one"}));
    right.open("git-commit-files", json!({"commit": "two"}));
    left.take_requests();
    let left_id = left.subscription().unwrap();
    let right_id = right.subscription().unwrap();
    let a = preview_entry(&left, "file:a", 1);
    let b = preview_entry(&right, "file:b", 2);
    publish(
        &mut left,
        left_id,
        0,
        &a,
        diff("one", "a", "LEFT-CONTENT"),
        false,
    );
    publish(
        &mut right,
        right_id,
        0,
        &b,
        diff("two", "b", "RIGHT-CONTENT"),
        false,
    );
    select(&mut right, "data.move-up", "file:a");
    let text = rendered(&mut right);
    assert!(text.contains("RIGHT-CONTENT"));
    assert!(!text.contains("LEFT-CONTENT"));
}

#[test]
fn revisiting_a_file_displays_its_previous_preview_until_the_read_completes() {
    let mut pages = Pages::default();
    pages.resize(100, 24);
    pages.command("files", 1);
    pages.take_requests();
    let id = pages.subscription().unwrap();
    let a = preview_entry(&pages, "file:a", 1);
    let b = preview_entry(&pages, "file:b", 2);
    let text = |path: &str, text: &str| PreviewProjection {
        panes: vec![PreviewPane::Surface {
            id: "main".into(),
            path: path.into(),
            header: String::new(),
            loading: false,
            content: PreviewContent::Text { text: text.into() },
        }],
        layout: PreviewLayout::Rows,
    };
    publish(&mut pages, id, 0, &a, text("file:a", "FIRST FILE"), false);
    let (_, middle) = select(&mut pages, "data.move-down", "file:b");
    publish(
        &mut pages,
        id,
        middle,
        &b,
        text("file:b", "SECOND FILE"),
        false,
    );
    assert!(rendered(&mut pages).contains("SECOND FILE"));

    let (_, returned) = select(&mut pages, "data.move-up", "file:a");
    assert!(rendered(&mut pages).contains("FIRST FILE"));
    let fresh = preview_entry(&pages, "file:a", 3);
    publish(
        &mut pages,
        id,
        returned,
        &fresh,
        text("file:a", "FRESH CONTENT"),
        false,
    );
    assert!(rendered(&mut pages).contains("FRESH CONTENT"));
}
