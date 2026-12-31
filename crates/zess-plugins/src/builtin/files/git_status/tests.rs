use super::*;
use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use zess_plugin::{BufferPlugin, FileBadge, ItemSelection, PluginContext};
use zess_services::NativeServices;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "zess-files-git-status-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn plugin(&self) -> (super::super::Files, PluginInput) {
        let services = Rc::new(RefCell::new(NativeServices::new(&self.0).unwrap()));
        (
            super::super::Files::new(services),
            PluginInput {
                buffer_id: 1,
                view_id: 1,
                generation: 1,
                preview_debounce: Duration::ZERO,
                preview_area: None,
                event: "render".into(),
                argument: serde_json::Value::Null,
                query: None,
                query_changes: None,
                resource_argument: None,
                options: serde_json::Value::Null,
                mode: zess_plugin::ModeId::NORMAL,
                selection: ItemSelection::default(),
                item_selection_source: zess_plugin::ItemSelectionSource::View,
                view_selection: None,
                register: None,
                context: PluginContext::default(),
            },
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn git(path: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .args(arguments)
        .env("GIT_AUTHOR_NAME", "Zess Test")
        .env("GIT_AUTHOR_EMAIL", "zess@example.invalid")
        .env("GIT_COMMITTER_NAME", "Zess Test")
        .env("GIT_COMMITTER_EMAIL", "zess@example.invalid")
        .current_dir(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn settle(plugin: &mut super::super::Files, input: &PluginInput) -> PluginOutput {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let output = plugin.update(input, &mut crate::TestHost).unwrap();
        assert!(
            !output
                .requests
                .iter()
                .any(|request| matches!(request, zess_plugin::HostRequest::Message { .. })),
            "{}",
            serde_json::to_string(&output).unwrap()
        );
        if !output.display.as_ref().unwrap().loading && !plugin.views[&(1, 1)].git_status.loading()
        {
            return output;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

#[test]
fn changed_paths_decorate_existing_files_and_their_directories() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("folder")).unwrap();
    fs::write(fixture.0.join("folder/note.txt"), "before\n").unwrap();
    fs::write(fixture.0.join("deleted.txt"), "before\n").unwrap();
    fs::write(fixture.0.join("replaced"), "before\n").unwrap();
    git(&fixture.0, &["init", "--quiet"]);
    git(&fixture.0, &["add", "."]);
    git(&fixture.0, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(fixture.0.join("folder/note.txt"), "after\n").unwrap();
    fs::remove_file(fixture.0.join("deleted.txt")).unwrap();
    fs::remove_file(fixture.0.join("replaced")).unwrap();
    fs::create_dir(fixture.0.join("replaced")).unwrap();
    fs::write(fixture.0.join("replaced/new.txt"), "new\n").unwrap();
    fs::write(fixture.0.join("new.txt"), "new\n").unwrap();
    let (mut plugin, mut input) = fixture.plugin();
    input.event = "navigate".into();
    input.argument = serde_json::json!({"path":"folder/note.txt"});
    plugin.update(&input, &mut crate::TestHost).unwrap();
    input.event = "render".into();
    let output = settle(&mut plugin, &input);
    let files = output.workspace_files.unwrap();
    assert!(
        !files.entries[""]
            .iter()
            .any(|entry| entry.path == "deleted.txt")
    );
    let badges = files.badges.unwrap();
    assert_eq!(badges.get("folder", true), Some(FileBadge::Modified));
    assert_eq!(
        badges.get("folder/note.txt", false),
        Some(FileBadge::Modified)
    );
    assert_eq!(badges.get("replaced", true), Some(FileBadge::Modified));
    assert_eq!(badges.get("new.txt", false), Some(FileBadge::Untracked));
    assert!(output.watches.unwrap().contains(&QueryWatch::GitStatus));
}

#[test]
fn disabling_or_leaving_cancels_pending_decorations() {
    let fixture = Fixture::new();
    let (plugin, input) = fixture.plugin();
    let mut status = GitStatus::default();
    for event in [Event::Unknown, Event::ViewLeaving] {
        status.state =
            State::Loading(Task::start(&plugin.services, QueryRequest::GitDecorations {}).unwrap());
        let mut output = PluginOutput::default();
        status
            .update(
                &plugin.services,
                event,
                &input,
                event == Event::ViewLeaving,
                &mut output,
            )
            .unwrap();
        assert!(matches!(status.state, State::Unloaded));
        assert!(output.watches.unwrap_or_default().is_empty());
        assert_eq!(
            plugin.services.borrow_mut().call_script(
                &mut zess_services::ScriptJobs::default(),
                "service.stats",
                &serde_json::Value::Null
            )["jobs"],
            0
        );
    }
}

#[test]
fn filesystem_refreshes_do_not_restart_decoration_queries() {
    let fixture = Fixture::new();
    let (plugin, mut input) = fixture.plugin();
    let mut status = GitStatus {
        state: State::Ready,
        ..GitStatus::default()
    };
    input.query_changes = Some(zess_plugin::QueryChanges::Watched(vec![
        QueryWatch::Directory {
            path: String::new(),
        },
    ]));
    status
        .update(
            &plugin.services,
            Event::FsChanged,
            &input,
            true,
            &mut PluginOutput::default(),
        )
        .unwrap();
    assert!(matches!(status.state, State::Ready));
    input.query_changes = Some(zess_plugin::QueryChanges::Watched(vec![
        QueryWatch::GitStatus,
    ]));
    status
        .update(
            &plugin.services,
            Event::FsChanged,
            &input,
            true,
            &mut PluginOutput::default(),
        )
        .unwrap();
    assert!(matches!(status.state, State::Loading(_)));
}

#[test]
fn an_accepted_stage_scan_replaces_the_pending_cold_decoration_read() {
    use zess_git::{
        GitEntry, GitLineCountPhase, GitStatusRevision, GitWorktreeSnapshot, TrackedChange,
        WorktreeEntryStatus,
    };

    let fixture = Fixture::new();
    let (plugin, input) = fixture.plugin();
    let mut status = GitStatus {
        state: State::Loading(
            Task::start(&plugin.services, QueryRequest::GitDecorations {}).unwrap(),
        ),
        ..GitStatus::default()
    };
    let scan = GitStatusRevision::next();
    plugin
        .services
        .borrow_mut()
        .observe_git_worktree(&GitWorktreeSnapshot {
            workspace: fixture.0.clone(),
            worktree: fixture.0.clone(),
            scan,
            line_counts: GitLineCountPhase::Pending,
            entries: vec![GitEntry {
                path: "note.txt".into(),
                original_path: None,
                status: WorktreeEntryStatus::Tracked {
                    index: TrackedChange::Added,
                    worktree: TrackedChange::Unmodified,
                },
                line_stats: None,
            }],
            path_warning: None,
        });
    let mut output = PluginOutput::default();
    status
        .update(&plugin.services, Event::Unknown, &input, true, &mut output)
        .unwrap();
    assert_eq!(
        status.badges().get("note.txt", false),
        Some(FileBadge::Added)
    );
    assert_eq!(status.shared_scan(), Some(scan));
    assert_eq!(output.watches.unwrap(), [QueryWatch::GitStatus]);
    assert_eq!(
        plugin.services.borrow_mut().call_script(
            &mut zess_services::ScriptJobs::default(),
            "service.stats",
            &serde_json::Value::Null
        )["jobs"],
        0
    );
}

#[test]
fn disabling_decorations_restores_plain_file_rows() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    fs::write(fixture.0.join("note.txt"), "new\n").unwrap();
    let (mut plugin, mut input) = fixture.plugin();
    let files = settle(&mut plugin, &input).workspace_files.unwrap();
    assert_eq!(
        files.badges.unwrap().get("note.txt", false),
        Some(FileBadge::Untracked)
    );
    input.options = serde_json::json!({"git-status":false});
    let output = plugin.update(&input, &mut crate::TestHost).unwrap();
    let files = output.workspace_files.unwrap();
    assert!(
        files.entries[""]
            .iter()
            .any(|entry| entry.path == "note.txt")
    );
    assert!(files.badges.is_none());
    assert!(
        output
            .watches
            .unwrap()
            .iter()
            .all(|watch| *watch != QueryWatch::GitStatus)
    );
    input.options = serde_json::json!({"git-status":"false"});
    assert_eq!(
        plugin
            .update(&input, &mut crate::TestHost)
            .err()
            .unwrap()
            .to_string(),
        "git-status must be a boolean"
    );
}

#[test]
fn non_git_directories_keep_their_plain_file_rows() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "plain\n").unwrap();
    let (mut plugin, input) = fixture.plugin();
    let files = settle(&mut plugin, &input).workspace_files.unwrap();
    let [entry] = files.entries[""].as_slice() else {
        panic!("the Files publication should contain note.txt");
    };
    assert_eq!(entry.path, "note.txt");
    assert!(files.badges.unwrap().is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_names_keep_other_files_and_their_decorations_visible() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let fixture = Fixture::new();
    git(&fixture.0, &["init", "--quiet"]);
    let raw_path = fixture.0.join(OsStr::from_bytes(b"note-\xff"));
    fs::write(raw_path, "raw\n").unwrap();
    fs::write(fixture.0.join("note-\u{fffd}"), "unicode\n").unwrap();
    let (mut plugin, input) = fixture.plugin();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut notices = Vec::new();
    let files = loop {
        let output = plugin.update(&input, &mut crate::TestHost).unwrap();
        notices.extend(
            output
                .requests
                .into_iter()
                .filter_map(|request| match request {
                    zess_plugin::HostRequest::Message { text } => Some(text),
                    _ => None,
                }),
        );
        if !output.display.unwrap().loading && !plugin.views[&(1, 1)].git_status.loading() {
            break output.workspace_files.unwrap();
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    };
    let paths: Vec<_> = files.entries[""]
        .iter()
        .filter_map(|entry| (entry.path != ".git").then_some(entry.path.as_str()))
        .collect();
    assert_eq!(paths, ["note-\u{fffd}"]);
    assert_eq!(
        files.badges.unwrap().get("note-\u{fffd}", false),
        Some(FileBadge::Untracked)
    );
    notices.sort();
    assert_eq!(
        notices,
        [
            "Git status: Skipped 1 Git entry with a non-UTF-8 path",
            "Skipped 1 directory entry with a non-UTF-8 name",
        ]
    );
}

#[test]
fn broken_repositories_report_the_error_without_hiding_files() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join(".git"), "gitdir: missing\n").unwrap();
    fs::write(fixture.0.join("note.txt"), "plain\n").unwrap();
    let (mut plugin, input) = fixture.plugin();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut error = None;
    let mut visible = false;
    loop {
        let output = plugin.update(&input, &mut crate::TestHost).unwrap();
        for request in output.requests {
            if let zess_plugin::HostRequest::Message { text } = request {
                error = Some(text);
            }
        }
        visible |= output
            .workspace_files
            .unwrap()
            .entries
            .get("")
            .is_some_and(|entries| entries.iter().any(|entry| entry.path == "note.txt"));
        if error.is_some() && visible {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(error.unwrap().starts_with("Git status:"));
    assert!(matches!(
        plugin.views[&(1, 1)].git_status.state,
        State::Ready
    ));
    let before = plugin.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &serde_json::Value::Null,
    )["next_handle"]
        .as_u64()
        .unwrap();
    let output = plugin.update(&input, &mut crate::TestHost).unwrap();
    assert!(
        !output
            .requests
            .iter()
            .any(|request| matches!(request, zess_plugin::HostRequest::Message { .. }))
    );
    let after = plugin.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &serde_json::Value::Null,
    )["next_handle"]
        .as_u64()
        .unwrap();
    assert_eq!(after, before + 1);
}
