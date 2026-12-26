use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use zess_protocol::{SemanticRow, SurfaceSnapshot, ViewContent, ViewSnapshot, VisibleTextLine};

use super::*;

mod command_catalog;
mod count_input;
mod file_reload;
mod file_yank;
mod files_find;
mod files_navigation;
mod files_projection;
mod filters;
mod git_command;
mod git_navigation;
mod help;
mod input;
mod item_scroll;
mod language;
#[cfg(unix)]
mod lsp_definition;
mod mode_labels;
mod native_plugins;
mod outline;
mod preview_config;
mod preview_surfaces;
mod prompt_lifecycle;
mod regex_input;
mod resource_documents;
mod resource_reload;
mod simulation;
mod status;
mod sync_state;
mod text_input;
mod theme;
mod workspace_search;

pub(super) use files_projection::project_workspace_files;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "zess-session-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, source: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, source).unwrap();
        path
    }

    fn session(&self, files: &[PathBuf]) -> Session {
        let session = Session::new(self.0.clone(), files, None).unwrap();
        assert!(session.generation > 0, "{}", session.client_state.status);
        session
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn git(fixture: &Fixture, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Zess Tests",
            "-c",
            "user.email=zess@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(&fixture.0)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn repository() -> (Fixture, PathBuf) {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "historical\n").unwrap();
    git(&fixture, &["init", "--quiet"]);
    git(&fixture, &["add", "note.txt"]);
    git(&fixture, &["commit", "--quiet", "-m", "initial"]);
    fs::write(&path, "working\n").unwrap();
    (fixture, path)
}

fn settle(session: &mut Session) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        for view in session.client_state.views.values_mut() {
            if view.wake_at.is_some() {
                view.wake_at = Some(Instant::now());
            }
        }
        session.tick();
        if session.client_state.pending_diff_source.is_none()
            && session
                .client_state
                .views
                .values()
                .all(|view| view.wake_at.is_none())
        {
            break;
        }
        assert!(Instant::now() < deadline, "{}", session.client_state.status);
        thread::yield_now();
    }
}

fn open_history(session: &mut Session) {
    session
        .open_plugin(session.client_state.focus, "git-history", json!({}))
        .unwrap();
    settle(session);
}

fn wait_until(session: &mut Session, mut condition: impl FnMut(&mut Session) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        session.tick();
        if condition(session) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for an update: {}",
            session.client_state.status
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn view_snapshot(session: &mut Session, view: ViewId) -> ViewSnapshot {
    session
        .snapshot()
        .views
        .into_iter()
        .find(|current| current.view_id == view)
        .unwrap()
}

fn item_rows(content: &ViewContent) -> &[SemanticRow] {
    let ViewContent::Items { rows } = content else {
        panic!("expected item rows")
    };
    rows
}

fn text_lines(content: &ViewContent) -> &[VisibleTextLine] {
    let ViewContent::Text { lines } = content else {
        panic!("expected text lines")
    };
    lines
}

fn prompt_text(session: &mut Session) -> String {
    let prompt = session
        .snapshot()
        .prompt
        .expect("expected an active prompt");
    format!("{}{}", prompt.label, prompt.text)
}

fn selected_row(session: &Session, id: ViewId) -> &DisplayRow {
    let view = &session.client_state.views[&id];
    let primary = view.location.selection.primary.as_ref().unwrap();
    view.location
        .display
        .rows
        .iter()
        .find(|row| &row.id == primary)
        .unwrap()
}

fn preview_buffer(session: &Session, source: ViewId) -> BufferId {
    let group = session
        .client_state
        .views
        .page(source)
        .previews
        .as_ref()
        .unwrap();
    group
        .members
        .iter()
        .find(|slot| slot.id == group.active)
        .unwrap()
        .buffer()
}

fn preview_surface(session: &Session, source: ViewId) -> &pages::PreviewSurface {
    let RenderTarget::Surface { page, slot } = session.active_preview(source).unwrap() else {
        panic!("expected a passive preview")
    };
    session.client_state.views.surface(page, &slot).unwrap()
}

fn preview_text(session: &Session, source: ViewId) -> String {
    let buffer = preview_buffer(session, source);
    let Buffer::PreviewText { text, .. } = session.buffers.get(&buffer).unwrap() else {
        panic!("expected text preview for {source}")
    };
    text.text()
}

fn preview_surface_snapshot(session: &mut Session, source: ViewId) -> SurfaceSnapshot {
    let RenderTarget::Surface { page, slot } = session.active_preview(source).unwrap() else {
        panic!("expected a passive preview")
    };
    let page_id = session.client_state.views.main(page);
    session
        .snapshot()
        .surfaces
        .into_iter()
        .find(|surface| surface.page_id == page_id && surface.slot_id == slot)
        .unwrap()
}

fn preview_groups(session: &Session) -> impl Iterator<Item = &pages::PreviewSlots> {
    session
        .client_state
        .views
        .pages()
        .filter_map(|page| page.previews.as_ref())
}

fn panes(session: &Session) -> Vec<(ViewId, usize, usize, usize, usize)> {
    let mut rectangles = Vec::new();
    let mut pages = Vec::new();
    session
        .client_state
        .layout
        .as_ref()
        .unwrap()
        .page_rectangles(
            Rect {
                x: 0,
                y: 0,
                width: session.client_state.width as usize,
                height: session.client_state.height.saturating_sub(1) as usize,
            },
            &mut pages,
        );
    for (page, area) in pages {
        session
            .client_state
            .views
            .rectangles(page, area, &mut rectangles);
    }
    rectangles
        .into_iter()
        .filter_map(|(target, rect)| match target {
            RenderTarget::View(id) => Some((id, rect.x, rect.y, rect.width, rect.height)),
            RenderTarget::Surface { .. } => None,
        })
        .collect()
}

#[test]
fn system_copy_uses_the_same_command_for_default_and_custom_bindings() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    let content = "中文 clipboard\nsecond line\n";
    fs::write(&path, content).unwrap();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        "configure\n  keys text (normal select)\n    \"y\" \"yank-to-clipboard\"\n",
    )
    .unwrap();
    for custom in [false, true] {
        let mut session = Session::new(
            fixture.0.clone(),
            std::slice::from_ref(&path),
            if custom { Some(config.clone()) } else { None },
        )
        .unwrap();
        assert!(session.generation > 0, "{}", session.client_state.status);
        session.input("%");
        if !custom {
            session.input("y");
            assert!(
                !session.flush_clipboard_writes(|_| panic!("ordinary yank copied to clipboard"))
            );
            session.input("space");
            let (scopes, mode) = session.key_context();
            session.scripts.as_ref().unwrap().with_keymap(|keymap| {
                let binding = keymap
                    .effective_bindings_ids(&scopes, mode)
                    .into_iter()
                    .find(|binding| binding.keys == ["space", "y"])
                    .unwrap();
                assert_eq!(binding.command, "yank-to-clipboard");
            });
            session.scripts.as_ref().unwrap().with_commands(|catalog| {
                let command = catalog
                    .iter()
                    .find(|command| command.id == "yank-to-clipboard")
                    .unwrap();
                assert_eq!(command.description, "Copy selections to clipboard");
            });
        }
        session.input("y");
        let mut copies = Vec::new();
        session.flush_clipboard_writes(|text| {
            copies.push(text);
            Ok(())
        });
        assert_eq!(copies, [content]);
        session.snapshot();
        session.snapshot();
        assert!(
            !session
                .flush_clipboard_writes(|_| panic!("publishing state repeated clipboard write"))
        );
        assert!(!session.modified());
    }
}

fn input_command(session: &mut Session, command: &str) {
    session.input(":");
    for ch in command.chars() {
        session.input(&ch.to_string());
    }
    session.input("Enter");
}

#[test]
fn file_reload_and_its_alias_restore_disk_content_with_undo() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "old").unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    fs::write(&path, "new").unwrap();
    session.command("rl").unwrap();
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    let text = session.buffers.get_mut(&buffer).unwrap().text().unwrap();
    assert_eq!(text.text(), "new");
    assert!(!text.modified());
    session.input("u");
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .unwrap()
            .text()
            .unwrap()
            .text(),
        "!old"
    );
    assert!(session.modified());
}

#[test]
fn command_aliases_resolve_to_one_completion_entry() {
    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let candidates = session.command_candidates("rl");
    assert_eq!(candidates[0].name, "reload");
    assert_eq!(
        candidates
            .iter()
            .filter(|candidate| candidate.name == "reload")
            .count(),
        1
    );
    let candidates = session.command_candidates("");
    assert!(
        !candidates
            .iter()
            .any(|candidate| candidate.name == "rl" || candidate.name == "q")
    );
}

#[test]
fn clipboard_reply_is_applied_to_the_requested_buffer() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    for key in ["\"", "*", "p"] {
        session.input(key);
    }
    let (id, primary) = session.clipboard_request().unwrap();
    assert!(primary);
    session.complete_clipboard_read(id, Some("external".into()), None);
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .unwrap()
            .text()
            .unwrap()
            .text(),
        "external"
    );
}

#[test]
fn later_input_cancels_an_outstanding_clipboard_reply() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    for key in ["\"", "+", "p"] {
        session.input(key);
    }
    let (id, _) = session.clipboard_request().unwrap();
    session.input("i");
    session.input("x");
    session.complete_clipboard_read(id, Some("stale".into()), None);
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .unwrap()
            .text()
            .unwrap()
            .text(),
        "x"
    );
}

#[test]
fn a_failed_scratch_save_does_not_leave_an_error_on_later_close_commands() {
    let fixture = Fixture::new();
    for command in ["q", "q!"] {
        let mut session = fixture.session(&[]);
        input_command(&mut session, "new");
        input_command(&mut session, "w");
        assert_eq!(
            session.client_state.status.to_string(),
            "buffer has no file name"
        );
        input_command(&mut session, command);
        assert!(!session.exiting());
        assert!(session.client_state.status.is_empty());
        assert!(session.active_prompt().is_none());
    }
}

#[test]
fn quitting_is_rejected_when_a_hidden_document_has_unsaved_changes() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "source").unwrap();
    let mut session = fixture.session(&[path]);
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    input_command(&mut session, "new");
    let scratch = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    for _ in 0..session.client_state.client_actions.len() {
        let id = session
            .client_state
            .client_actions
            .first()
            .expect("workspace actions should remain queued until acknowledged")
            .id;
        assert_eq!(
            session.begin_operation(
                "workspace",
                &zess_protocol::CommandAction::AcknowledgeClientAction { action_id: id }
            ),
            Some(zess_protocol::CommandOutcome::Applied)
        );
    }
    input_command(&mut session, "q");
    let action = session
        .client_state
        .client_actions
        .iter()
        .find(|action| matches!(action.kind, zess_protocol::ClientActionKind::Close { .. }))
        .unwrap()
        .id;
    assert!(matches!(
        session.begin_operation(
            "quit",
            &zess_protocol::CommandAction::ClientExit {
                action_id: action,
                buffer_id: scratch,
            },
        ),
        Some(zess_protocol::CommandOutcome::Failed { error: zess_error::ErrorReport { message, .. } })
            if message.contains("unsaved buffers")
    ));
    assert_eq!(
        session.client_state.views[&session.client_state.focus]
            .location
            .buffer,
        scratch
    );
    assert!(session.modified());
}

#[test]
fn rejected_buffer_switches_do_not_create_buffers_inside_file_layers() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "source").unwrap();
    fs::write(fixture.0.join("other.txt"), "other").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("e");
    let layer = session.client_state.focus;
    let buffers = session.snapshot().buffers;
    for command in ["new", "edit other.txt"] {
        assert!(session.command(command).is_err());
        assert_eq!(session.client_state.focus, layer);
        assert_eq!(session.snapshot().buffers, buffers);
    }
    assert!(
        session
            .request(
                layer,
                HostRequest::OpenFile {
                    path: "other.txt".into(),
                    line: 0,
                },
            )
            .is_err()
    );
    assert_eq!(session.client_state.focus, layer);
    assert_eq!(session.snapshot().buffers, buffers);
}

#[test]
fn draft_layers_reject_plugin_buffer_switches() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let source = session.client_state.focus;
    session
        .request(
            source,
            HostRequest::Layer {
                purpose: "draft".into(),
                text: "draft text".into(),
                inline: true,
            },
        )
        .unwrap();
    let layer = session.client_state.focus;
    let buffers = session.snapshot().buffers;
    for command in ["files", "git", "outline"] {
        assert!(session.command(command).is_err());
        assert_eq!(session.client_state.focus, layer);
        assert_eq!(session.snapshot().buffers, buffers);
    }
}

#[test]
fn closing_a_parent_finishes_its_draft_layer_and_keeps_the_parent_open() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let source = session.client_state.focus;
    session
        .request(
            source,
            HostRequest::Layer {
                purpose: "draft".into(),
                text: "draft text".into(),
                inline: true,
            },
        )
        .unwrap();
    let layer = session.client_state.focus;
    let buffer = session.client_state.views[&layer].location.buffer;
    session.focus_view(source).unwrap();
    session.command("quit").unwrap();
    assert!(!session.exiting());
    assert_eq!(session.client_state.focus, source);
    assert_eq!(session.client_state.views.values().count(), 1);
    assert_eq!(session.client_state.views.child(source), None);
    assert_eq!(session.client_state.views.parent(layer), None);
    assert!(!session.buffers.contains_key(&buffer));
    assert_eq!(
        session.client_state.views[&source].location.memories["draft:draft"]["text"],
        "draft text"
    );
}

#[test]
fn refreshing_files_updates_the_preview_without_changing_the_layout_or_selection() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "before preview").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    assert_eq!(preview_text(&session, source), "before preview");
    let target = session.active_preview(source).unwrap();
    let selection =
        serde_json::to_value(&session.client_state.views[&source].location.selection).unwrap();
    let rectangles = panes(&session);
    fs::write(fixture.0.join("note.txt"), "after preview").unwrap();
    fs::write(fixture.0.join("new.txt"), "new").unwrap();
    session.input("R");
    let text = preview_text(&session, source);
    assert!(["before preview", "after preview"].contains(&text.as_str()));
    assert_eq!(session.active_preview(source).unwrap(), target);
    settle(&mut session);
    assert_eq!(preview_text(&session, source), "after preview");
    assert_eq!(
        session.client_state.views[&source]
            .location
            .display
            .rows
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["new.txt", "note.txt"]
    );
    assert_eq!(session.client_state.focus, source);
    assert_eq!(session.active_preview(source).unwrap(), target);
    assert_eq!(
        serde_json::to_value(&session.client_state.views[&source].location.selection).unwrap(),
        selection
    );
    assert_eq!(panes(&session), rectangles);
}

#[test]
fn saving_text_invalidates_cached_previews_and_directory_metadata() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "old").unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));
    let preview = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "fs.preview",
        &json!({"path":"note.txt"}),
    );
    assert_eq!(preview["text"], "old");
    session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "fs.list",
        &json!({"path":""}),
    );
    let editor = session.client_state.focus;
    session.command("vsplit").unwrap();
    session.command("files").unwrap();
    settle(&mut session);
    session.focus_view(editor).unwrap();
    for key in ["i", "n", "e", "w", "Esc"] {
        session.input(key);
    }
    session.command("write").unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "newold");
    let preview = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "fs.preview",
        &json!({"path":"note.txt"}),
    );
    assert_eq!(preview["text"], "newold");
    let listing = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "fs.list",
        &json!({"path":""}),
    );
    assert_eq!(listing["entries"][0]["size"], 6);
    settle(&mut session);
    let group = preview_groups(&session).next().unwrap();
    let buffer = group
        .members
        .iter()
        .find(|slot| slot.id == group.active)
        .unwrap()
        .buffer();
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .unwrap()
            .text()
            .unwrap()
            .text(),
        "newold"
    );
}

#[test]
fn closing_one_file_view_keeps_the_other_views_requests_alive() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("folder")).unwrap();
    fs::write(fixture.0.join("folder/note.txt"), "visible child").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("l");
    session.command("vsplit").unwrap();
    let clone = session.client_state.focus;
    assert_ne!(clone, source);
    session.command("quit").unwrap();
    session.focus_view(source).unwrap();
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&source]
            .location
            .display
            .rows
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["folder", "folder/note.txt"]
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

#[test]
fn leaving_a_file_view_releases_its_pending_subscriptions() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "preview").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    assert!(
        session.services.borrow_mut().call_script(
            &mut zess_services::ScriptJobs::default(),
            "service.stats",
            &json!({})
        )["jobs"]
            .as_u64()
            .unwrap()
            > 0
    );
    session.command("new").unwrap();
    assert_eq!(
        session.services.borrow_mut().call_script(
            &mut zess_services::ScriptJobs::default(),
            "service.stats",
            &json!({})
        )["jobs"],
        0
    );
}

#[test]
fn refreshing_files_keeps_an_open_outline_unchanged() {
    let fixture = Fixture::new();
    let path = fixture.0.join("sample.rs");
    fs::write(&path, "fn alpha() {}\n").unwrap();
    let mut session = fixture.session(&[path]);
    session.resize(160, 30);
    session.command("outline").unwrap();
    let outline = session.client_state.focus;
    let display =
        serde_json::to_value(&session.client_state.views[&outline].location.display).unwrap();
    session.command("vsplit").unwrap();
    session.command("files").unwrap();
    settle(&mut session);
    assert_eq!(
        session.client_state.views[&outline]
            .location
            .display
            .rows
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>(),
        ["  function_item alpha"]
    );
    let outline_content = view_snapshot(&mut session, outline).content;
    session.input("R");
    settle(&mut session);
    assert_eq!(
        serde_json::to_value(&session.client_state.views[&outline].location.display).unwrap(),
        display
    );
    assert_eq!(
        view_snapshot(&mut session, outline).content,
        outline_content
    );
}

#[test]
fn starting_with_a_directory_requests_its_file_tree() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[PathBuf::from(".")]);
    assert!(
        session
            .snapshot()
            .client_actions
            .iter()
            .any(|action| matches!(
                &action.kind, zess_protocol::ClientActionKind::OpenPage { source }
                    if source.kind.as_str() == "files" && source.argument == json!({"path": ""})
            ))
    );
}

#[test]
fn attaching_with_a_directory_requests_its_tree_and_keeps_the_open_document() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "source\n").unwrap();
    let directory = fixture.0.join("folder");
    fs::create_dir(&directory).unwrap();
    let mut session = fixture.session(std::slice::from_ref(&path));

    session.open_paths(&[directory.to_string_lossy().into_owned()]);
    assert!(
        session
            .snapshot()
            .client_actions
            .iter()
            .any(|action| matches!(
                &action.kind, zess_protocol::ClientActionKind::OpenPage { source }
                    if source.kind.as_str() == "files" && source.argument == json!({"path": "folder"})
            ))
    );
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    let Buffer::Text(text) = &session.buffers[&buffer] else {
        panic!("{}", session.client_state.status)
    };
    assert_eq!(text.path(), Some(path.as_path()));
}

#[test]
fn opening_an_unreadable_file_reports_its_path_and_cause_alongside_startup_errors() {
    let fixture = Fixture::new();
    let config = fixture.write("init.w", "error \"invalid startup configuration\"\n");
    let file = fixture.0.join("binary.txt");
    let bytes = vec![0xff];
    fs::write(&file, &bytes).unwrap();
    let file = fs::canonicalize(file).unwrap();
    let cause = String::from_utf8(bytes).unwrap_err();

    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    let before = session.snapshot();
    assert!(
        before
            .status
            .errors
            .iter()
            .any(|error| error.message == "reload failed"),
        "{}",
        before.status
    );
    session.open_paths(&[file.to_string_lossy().into_owned()]);

    let after = session.snapshot();
    let Some([error]) = after
        .status
        .errors
        .strip_prefix(before.status.errors.as_slice())
    else {
        panic!(
            "expected a new file error alongside the startup errors: {}",
            after.status
        );
    };
    assert_eq!(error.message, format!("read {}", file.display()));
    assert_eq!(
        error.source.as_deref(),
        Some(&zess_error::ErrorReport::from_error(&cause))
    );

    let delta = zess_protocol::SessionDelta::between(&before, &after);
    let delta = serde_json::to_vec(&delta).unwrap();
    let delta: zess_protocol::SessionDelta = serde_json::from_slice(&delta).unwrap();
    let mut received = before;
    delta.apply(&mut received);
    assert_eq!(received.status, after.status);
}

#[test]
fn rejecting_an_outside_directory_keeps_the_open_file_layer() {
    let fixture = Fixture::new();
    let outside = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "source\n").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("e");
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    let focus = session.client_state.focus;
    let buffer = session.client_state.views[&focus].location.buffer;

    session.open_paths(&[outside.0.to_string_lossy().into_owned()]);

    assert_eq!(
        session.client_state.status.to_string(),
        "directory must remain within the session workspace: prefix not found"
    );
    assert_eq!(session.client_state.focus, focus);
    assert_eq!(session.client_state.views[&focus].location.buffer, buffer);
    assert!(session.client_state.views.parent(focus).is_some());
    let Buffer::Text(text) = session.buffers.get_mut(&buffer).unwrap() else {
        panic!("expected a text file layer")
    };
    assert_eq!(text.path(), Some(path.as_path()));
    assert_eq!(text.text(), "!source\n");
    assert!(text.modified());
}

#[test]
fn opening_files_uses_the_same_action_for_default_and_custom_bindings() {
    let scripts = Fixture::new();
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "source").unwrap();
    let config = scripts.write(
        "custom-key.w",
        "configure\n  keys files (normal select)\n    \"o\" \"files.open\"",
    );
    for keys in [vec!["Enter"], vec!["g", "f"], vec!["o"]] {
        let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
        session.command("files").unwrap();
        settle(&mut session);
        let source = session.client_state.focus;
        for key in keys {
            session.input(key);
        }
        assert_eq!(session.client_state.focus, source);
        assert_eq!(
            session.client_state.views.values().count(),
            1,
            "{}",
            session.client_state.status
        );
        assert!(preview_groups(&session).next().is_none());
        let buffer = session.client_state.views[&source].location.buffer;
        let Buffer::Text(text) = &session.buffers[&buffer] else {
            panic!("{}", session.client_state.status)
        };
        assert_eq!(text.path(), Some(path.as_path()));
        assert_eq!(
            session
                .buffers
                .get_mut(&buffer)
                .unwrap()
                .text()
                .unwrap()
                .text(),
            "source"
        );
    }
}

#[test]
fn leaving_a_browser_closes_its_preview_and_preserves_other_editors() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "source").unwrap();
    for command in ["quit", "new", "edit note.txt"] {
        let mut session = fixture.session(std::slice::from_ref(&path));
        let editor = session.client_state.focus;
        session.command("vsplit").unwrap();
        session.command("files").unwrap();
        settle(&mut session);
        assert_eq!(session.client_state.views.values().count(), 2);
        session.command(command).unwrap();
        assert!(preview_groups(&session).next().is_none());
        assert!(
            session
                .client_state
                .views
                .values()
                .all(|view| !session.buffers[&view.location.buffer].is_preview())
        );
        let buffer = session.client_state.views[&editor].location.buffer;
        assert_eq!(
            session
                .buffers
                .get_mut(&buffer)
                .unwrap()
                .text()
                .unwrap()
                .text(),
            "source"
        );
    }
}

#[test]
fn preview_horizontal_scroll_stops_at_the_content_edges() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "short\n").unwrap();
    let configuration = Fixture::new();
    let config = configuration.0.join("config.w");
    fs::write(&config, "configure\n  files\n    preview-wrap #f\n").unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    for key in ["L", "H"] {
        session.input(key);
        let surface = preview_surface_snapshot(&mut session, source);
        assert_eq!(surface.horizontal_scroll, 0);
        assert_eq!(text_lines(&surface.content)[0].text.trim_end(), "short");
    }
    let text = format!("\t中文{}END\n", "0123456789".repeat(6));
    fs::write(fixture.0.join("note.txt"), &text).unwrap();
    session.input("R");
    settle(&mut session);
    let initial = preview_surface_snapshot(&mut session, source);
    session.input("L");
    assert_eq!(
        preview_surface_snapshot(&mut session, source).horizontal_scroll,
        1
    );
    for _ in 0..100 {
        session.input("L");
    }
    let end = preview_surface_snapshot(&mut session, source);
    let line = &text_lines(&end.content)[0];
    assert_ne!(line.text, text_lines(&initial.content)[0].text);
    assert!(line.text.trim_end().ends_with("END"), "{line:?}");
    session.input("L");
    assert_eq!(preview_surface_snapshot(&mut session, source), end);
    session.resize(200, 24);
    let surface = preview_surface_snapshot(&mut session, source);
    assert_eq!(surface.horizontal_scroll, 0);
    assert_eq!(text_lines(&surface.content)[0].text, text);
    session.resize(80, 24);
    session.snapshot();
    session.input("L");
    fs::write(fixture.0.join("note.txt"), "short\n").unwrap();
    session.input("R");
    settle(&mut session);
    let surface = preview_surface_snapshot(&mut session, source);
    assert_eq!(surface.horizontal_scroll, 0);
    assert_eq!(text_lines(&surface.content)[0].text.trim_end(), "short");
}

#[test]
fn directory_preview_horizontal_scroll_stops_at_the_content_edges() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("folder")).unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("L");
    assert_eq!(
        preview_surface_snapshot(&mut session, source).horizontal_scroll,
        0
    );
    let name = format!("{}END", "x".repeat(50));
    fs::write(fixture.0.join("folder").join(&name), "").unwrap();
    session.input("R");
    settle(&mut session);
    for _ in 0..100 {
        session.input("L");
    }
    let end = preview_surface_snapshot(&mut session, source);
    let snapshot = session.snapshot();
    let area = snapshot
        .layout
        .iter()
        .find(|area| {
            area.page_id == Some(end.page_id) && area.slot_id.as_ref() == Some(&end.slot_id)
        })
        .unwrap();
    assert_eq!(end.horizontal_scroll, name.len() - area.width);
    assert_eq!(item_rows(&end.content)[0].text, name);
    session.input("L");
    assert_eq!(preview_surface_snapshot(&mut session, source), end);
    session.input("H");
    assert_eq!(
        preview_surface_snapshot(&mut session, source).horizontal_scroll,
        end.horizontal_scroll - 1
    );
    session.resize(200, 24);
    assert_eq!(
        preview_surface_snapshot(&mut session, source).horizontal_scroll,
        0
    );
}

#[test]
fn directory_previews_show_contents_without_browser_selection_or_status() {
    let fixture = Fixture::new();
    let directory = fixture.0.join("folder");
    fs::create_dir(&directory).unwrap();
    for index in 0..30 {
        fs::write(directory.join(format!("{index:02}.txt")), "").unwrap();
    }
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    let surface = preview_surface_snapshot(&mut session, source);
    assert_eq!(surface.scroll, 0);
    assert_eq!(item_rows(&surface.content)[0].text, "00.txt");
    session.command("files.preview").unwrap();
    assert_eq!(session.client_state.focus, source);
    session.input("J");
    let surface = preview_surface_snapshot(&mut session, source);
    let rows = item_rows(&surface.content);
    assert_eq!(surface.scroll, 1);
    assert_eq!(rows[surface.scroll].text, "01.txt");
    assert_eq!(rows.len(), 30);
    let (scopes, _) = session.key_context();
    assert!(scopes.contains(&session.identities.intern_scope("files")));
}

#[test]
fn diff_previews_show_one_source_line_number_per_row() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let source = session.client_state.focus;
    session
        .show_preview(
            session.client_state.views.page_id(source),
            "note.txt".into(),
            PreviewContent::Diff {
                text: "@@ -5,2 +8,2 @@\n context\n-before\n+after\n".into(),
            },
            false,
        )
        .unwrap();
    let target = session.preview_target(source).unwrap();
    let view = view_snapshot(&mut session, target);
    let rows = item_rows(&view.content);
    assert_eq!(
        rows.iter()
            .map(|row| (row.line_number, row.text.as_str()))
            .collect::<Vec<_>>(),
        [
            (None, "@@ -5,2 +8,2 @@"),
            (Some(8), " context"),
            (Some(6), "-before"),
            (Some(9), "+after"),
        ]
    );
}

#[test]
fn cloned_directory_previews_keep_scroll_on_refresh_and_reset_for_a_new_path() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let source = session.client_state.focus;
    let directory = |name: &str, count| PreviewContent::Directory {
        column_alignment: zess_ui::ColumnAlignment::default(),
        rows: (0..count)
            .map(|index| DisplayRow {
                id: format!("{name}/{index:02}"),
                text: format!("{name}{index:02}"),
                ..DisplayRow::default()
            })
            .collect(),
    };
    session
        .show_preview(
            session.client_state.views.page_id(source),
            "A".into(),
            directory("A", 40),
            false,
        )
        .unwrap();
    let target = session.preview_target(source).unwrap();
    session.snapshot();
    for _ in 0..8 {
        session
            .execute_command("preview.move-down", &serde_json::json!({}))
            .unwrap();
    }
    session.focus_view(target).unwrap();
    session.command("vsplit").unwrap();
    let clone = session.client_state.focus;
    let first_line = |session: &mut Session, id| {
        let view = view_snapshot(session, id);
        item_rows(&view.content)[view.scroll].text.clone()
    };
    session
        .show_preview(
            session.client_state.views.page_id(source),
            "A".into(),
            directory("A", 40),
            false,
        )
        .unwrap();
    for view in [target, clone] {
        assert_eq!(first_line(&mut session, view), "A08");
    }
    session
        .show_preview(
            session.client_state.views.page_id(source),
            "B".into(),
            directory("B", 3),
            false,
        )
        .unwrap();
    for view in [target, clone] {
        assert_eq!(first_line(&mut session, view), "B00");
    }
}

#[test]
fn directory_preview_does_not_scroll_past_the_last_visible_row() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    session.resize(80, 8);
    let source = session.client_state.focus;
    let rows = (0..12)
        .map(|index| DisplayRow {
            id: index.to_string(),
            text: format!("row{index:02}"),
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
    let target = session.preview_target(source).unwrap();
    for _ in 0..20 {
        session
            .execute_command("preview.move-down", &serde_json::json!({}))
            .unwrap();
    }
    let view = &session.client_state.views[&target];
    assert_eq!(
        view.location.scroll,
        view.location.display.rows.len() - view.viewport_height
    );
}

#[test]
fn git_publishes_file_status_styles_alongside_the_selection() {
    let fixture = Fixture::new();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&fixture.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "--quiet"]);
    for name in ["modified.txt", "deleted.txt", "rename-before.txt"] {
        fs::write(fixture.0.join(name), "before\n").unwrap();
    }
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Zess",
        "-c",
        "user.email=zess@example.invalid",
        "commit",
        "--quiet",
        "-m",
        "Initial files",
    ]);
    fs::write(fixture.0.join("modified.txt"), "after\n").unwrap();
    fs::remove_file(fixture.0.join("deleted.txt")).unwrap();
    fs::write(fixture.0.join("added.txt"), "added\n").unwrap();
    fs::write(fixture.0.join("untracked.txt"), "new\n").unwrap();
    git(&["add", "added.txt"]);
    git(&["mv", "rename-before.txt", "renamed.txt"]);
    let mut session = fixture.session(&[]);
    session.resize(160, 24);
    session.command("git").unwrap();
    settle(&mut session);
    session.input("%");
    let source = session.client_state.focus;
    let view = view_snapshot(&mut session, source);
    let zess_protocol::ViewSelection::Items { ids, .. } = &view.selection else {
        panic!("expected a file selection");
    };
    let rows = item_rows(&view.content);
    for (name, style) in [
        ("added.txt", "git.added"),
        ("untracked.txt", "git.added"),
        ("modified.txt", "modified"),
        ("renamed.txt", "modified"),
        ("deleted.txt", "git.deleted"),
    ] {
        let id = format!("file:{name}");
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert!(ids.contains(&id), "{name}");
        assert_eq!(row.style, style, "{name}");
    }
}

#[test]
fn saving_a_fullscreen_file_layer_keeps_it_open_until_explicitly_closed() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    let original = "0123456789".repeat(6);
    fs::write(&path, &original).unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    let layout = panes(&session);
    let selection =
        serde_json::to_value(&session.client_state.views[&source].location.selection).unwrap();
    session.input("3");
    session.input("e");
    let layer = session.client_state.focus;
    assert_ne!(layer, source, "{}", session.client_state.status);
    assert_eq!(session.client_state.views.parent(layer), Some(source));
    assert_eq!(panes(&session), layout);
    let buffer = session.client_state.views[&layer].location.buffer;
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .unwrap()
            .text()
            .unwrap()
            .text(),
        original
    );
    let snapshot = session.snapshot();
    assert_eq!(
        snapshot.layout,
        [zess_protocol::ViewArea {
            view_id: Some(layer),
            page_id: None,
            slot_id: None,
            buffer_id: buffer,
            x: 0,
            y: 0,
            width: 80,
            height: 23,
        }],
    );
    session.input("C-w");
    session.input("l");
    assert_eq!(session.client_state.focus, layer);
    session.command("help").unwrap();
    assert!(
        session
            .execute_command("help.pin", &serde_json::json!({}))
            .is_err()
    );
    assert!(session.command("edit note.txt").is_err());
    assert!(session.client_state.help.is_some());
    assert_eq!(session.client_state.views.child(source), Some(layer));
    assert_eq!(session.client_state.views.parent(layer), Some(source));
    session
        .execute_command("help.close", &serde_json::json!({}))
        .unwrap();
    assert_eq!(session.client_state.focus, layer);
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    session.command("write").unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), format!("!{original}"));
    assert_eq!(session.client_state.focus, layer);
    assert_eq!(session.client_state.views.child(source), Some(layer));
    assert_eq!(panes(&session), layout);
    session.command("quit").unwrap();
    assert_eq!(session.client_state.focus, source);
    assert_eq!(panes(&session), layout);
    assert_eq!(
        serde_json::to_value(&session.client_state.views[&source].location.selection).unwrap(),
        selection
    );
    assert!(!session.client_state.views.contains_key(&layer));
    assert!(session.client_state.views[&source].count.is_empty());
    let saved = format!("!{original}");
    wait_until(&mut session, |session| {
        preview_text(session, source) == saved
    });
}

#[test]
fn closing_a_file_layer_discards_its_edits_without_changing_the_open_file() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "source").unwrap();
    let mut session = fixture.session(&[path]);
    let editor = session.client_state.focus;
    let buffer = session.client_state.views[&editor].location.buffer;
    for key in ["i", "?", "Esc"] {
        session.input(key);
    }
    session.command("vsplit").unwrap();
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.input("e");
    let layer = session.client_state.focus;
    let temporary = session.client_state.views[&layer].location.buffer;
    assert_ne!(temporary, buffer);
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    assert!(session.command("quit").is_err());
    assert_eq!(session.client_state.focus, layer);
    session.command("quit!").unwrap();
    assert_eq!(session.client_state.focus, source);
    let Buffer::Text(text) = session.buffers.get_mut(&buffer).unwrap() else {
        panic!()
    };
    assert_eq!(text.text(), "?source");
    assert!(text.modified());
    assert!(!session.buffers.contains_key(&temporary));
    assert_eq!(session.client_state.views[&editor].location.buffer, buffer);
    session.input("e");
    let reopened = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    let text = session.buffers.get_mut(&reopened).unwrap().text().unwrap();
    assert_eq!(text.text(), "source");
    assert!(!text.modified());
    session.command("quit").unwrap();
    session.command("buffer-next").unwrap();
}

#[test]
fn a_failed_file_layer_save_keeps_the_editor_and_its_changes() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "source").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("e");
    let layer = session.client_state.focus;
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(session.command("write").is_err());
    assert_eq!(session.client_state.focus, layer);
    let buffer = session.client_state.views[&layer].location.buffer;
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .unwrap()
            .text()
            .unwrap()
            .text(),
        "!source"
    );
    assert!(session.modified());
}

#[test]
fn saving_a_draft_layer_still_returns_its_text_to_parent_memory() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let source = session.client_state.focus;
    session
        .request(
            source,
            HostRequest::Layer {
                purpose: "draft".into(),
                text: "draft text".into(),
                inline: true,
            },
        )
        .unwrap();
    session.command("write").unwrap();
    assert_eq!(session.client_state.focus, source);
    assert_eq!(
        session.client_state.views[&source].location.memories["draft:draft"]["text"],
        "draft text"
    );
    assert_eq!(session.client_state.views.values().count(), 1);
    assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
}

#[test]
fn git_uses_the_shared_file_layer_action_and_closes_its_diff_with_the_browser() {
    let fixture = Fixture::new();
    let status = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&fixture.0)
        .status()
        .unwrap();
    assert!(status.success());
    fs::write(fixture.0.join("note.txt"), "source").unwrap();
    let mut session = fixture.session(&[]);
    session.command("vsplit").unwrap();
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    assert_eq!(selected_row(&session, source).id, "file:note.txt");
    session.input("e");
    assert_ne!(
        session.client_state.focus, source,
        "{}",
        session.client_state.status
    );
    let buffer = session.client_state.views[&session.client_state.focus]
        .location
        .buffer;
    assert_eq!(
        session
            .buffers
            .get_mut(&buffer)
            .unwrap()
            .text()
            .unwrap()
            .text(),
        "source"
    );
    session.command("quit").unwrap();
    assert_eq!(session.client_state.focus, source);
    assert!(
        session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .is_some()
    );
    session.command("quit").unwrap();
    assert!(preview_groups(&session).next().is_none());
    assert!(
        session
            .client_state
            .views
            .values()
            .all(|view| !session.buffers[&view.location.buffer].is_preview())
    );
}

#[test]
fn opening_git_source_finishes_browsing_even_when_the_file_already_has_a_view() {
    let fixture = Fixture::new();
    let status = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&fixture.0)
        .status()
        .unwrap();
    assert!(status.success());
    let path = fixture.0.join("note.txt");
    fs::write(&path, "source").unwrap();
    for (read_diff, keys) in [
        (false, vec!["g", "f"]),
        (true, vec!["g", "space"]),
        (false, vec!["g", "f"]),
    ] {
        let mut session = fixture.session(std::slice::from_ref(&path));
        let editor = session.client_state.focus;
        let buffer = session.client_state.views[&editor].location.buffer;
        session.command("vsplit").unwrap();
        session.command("git").unwrap();
        settle(&mut session);
        let browser = session.client_state.focus;
        if read_diff {
            session.command("git.preview").unwrap();
            assert_ne!(session.client_state.focus, browser);
        }
        for key in keys {
            session.input(key);
        }
        assert_eq!(
            session.client_state.focus, browser,
            "{}",
            session.client_state.status
        );
        assert_eq!(session.client_state.views[&editor].location.buffer, buffer);
        assert_eq!(session.client_state.views[&browser].location.buffer, buffer);
        assert_eq!(session.client_state.views.values().count(), 2);
        assert!(preview_groups(&session).next().is_none());
        assert!(
            session
                .client_state
                .views
                .values()
                .all(|view| !session.buffers[&view.location.buffer].is_preview())
        );
    }
}

#[test]
fn external_file_changes_refresh_browsing_without_disrupting_selection_or_layout() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("folder")).unwrap();
    let path = fixture.0.join("folder/note.txt");
    fs::write(&path, "before preview").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    session.input("l");
    settle(&mut session);
    session.input("j");
    settle(&mut session);
    let source = session.client_state.focus;
    assert_eq!(preview_text(&session, source), "before preview");
    let target = session.active_preview(source).unwrap();
    let selection =
        serde_json::to_value(&session.client_state.views[&source].location.selection).unwrap();
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .primary
            .as_deref(),
        Some("folder/note.txt")
    );
    let rectangles = panes(&session);

    fs::write(&path, "after! preview").unwrap();
    fs::write(fixture.0.join("folder/added.txt"), "added").unwrap();
    wait_until(&mut session, |session| {
        preview_text(session, source) == "after! preview"
            && session.client_state.views[&source]
                .location
                .display
                .rows
                .iter()
                .any(|row| row.id == "folder/added.txt")
    });

    assert_eq!(session.client_state.focus, source);
    assert_eq!(session.active_preview(source).unwrap(), target);
    assert_eq!(
        serde_json::to_value(&session.client_state.views[&source].location.selection).unwrap(),
        selection
    );
    assert_eq!(panes(&session), rectangles);
}

#[test]
fn an_external_commit_removes_committed_changes_and_clears_the_diff() {
    let fixture = Fixture::new();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Zess Tests",
                "-c",
                "user.email=zess@example.invalid",
            ])
            .args(args)
            .current_dir(&fixture.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "--quiet"]);
    let path = fixture.0.join("note.txt");
    fs::write(&path, "before baseline\n").unwrap();
    git(&["add", "note.txt"]);
    git(&["commit", "--quiet", "-m", "baseline"]);
    fs::write(&path, "after commit\n").unwrap();
    git(&["add", "note.txt"]);
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    let target = session.preview_target(source).unwrap();
    let buffer = session.client_state.views[&target].location.buffer;
    let Buffer::PreviewDiff { diff, .. } = &session.buffers[&buffer] else {
        panic!("expected staged diff")
    };
    assert_eq!(
        diff.raw.lines().skip(4).collect::<Vec<_>>(),
        ["@@ -1 +1 @@", "-before baseline", "+after commit"]
    );
    let target = session.preview_target(source).unwrap();
    let rectangles = panes(&session);
    assert_eq!(selected_row(&session, source).id, "file:note.txt");

    git(&["commit", "--quiet", "-m", "external commit"]);
    wait_until(&mut session, |session| {
        let target = session.preview_target(source).unwrap();
        let buffer = session.client_state.views[&target].location.buffer;
        session.client_state.views[&source]
            .location
            .display
            .rows
            .is_empty()
            && matches!(&session.buffers[&buffer], Buffer::PreviewRows {
                kind: PreviewRowKind::Directory, path, display,
            } if path.is_empty() && display.rows.is_empty())
    });

    assert_eq!(fs::read_to_string(&path).unwrap(), "after commit\n");
    assert!(
        session.client_state.views[&source]
            .location
            .selection
            .primary
            .is_none()
    );
    assert_eq!(
        session.client_state.views[&source]
            .location
            .selection
            .selected,
        [] as [std::string::String; 0]
    );
    assert_eq!(session.client_state.focus, source);
    assert_eq!(session.preview_target(source).unwrap(), target);
    assert_eq!(panes(&session), rectangles);
}

#[test]
fn file_browser_observations_are_shared_until_the_last_view_leaves() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("note.txt"), "preview").unwrap();
    let mut session = fixture.session(&[]);
    let stats = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    );
    assert_eq!(stats["observed_queries"], 0);
    assert_eq!(stats["watched_paths"], 0);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    let active = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    );
    assert_eq!(active["observed_queries"], 3);
    assert!(active["watched_paths"].as_u64().unwrap() > 0);

    session.command("vsplit").unwrap();
    settle(&mut session);
    let cloned = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    );
    assert_eq!(cloned["observed_queries"], active["observed_queries"]);
    assert_eq!(cloned["watched_paths"], active["watched_paths"]);
    session.command("quit").unwrap();
    session.focus_view(source).unwrap();
    let remaining = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    );
    assert_eq!(remaining["observed_queries"], active["observed_queries"]);
    assert_eq!(remaining["watched_paths"], active["watched_paths"]);
    session.command("new").unwrap();
    let stopped = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    );
    assert_eq!(stopped["observed_queries"], 0);
    assert_eq!(stopped["watched_paths"], 0);
    assert_eq!(stopped["jobs"], 0);
}

#[test]
fn leaving_files_releases_browser_observations_and_reopening_reads_current_contents() {
    let fixture = Fixture::new();
    let path = fixture.0.join("note.txt");
    fs::write(&path, "old preview").unwrap();
    let mut session = fixture.session(&[]);
    session.command("files").unwrap();
    settle(&mut session);
    let source = session.client_state.focus;
    session.command("new").unwrap();
    assert!(
        session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .is_none()
    );
    let stats = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    );
    assert_eq!(stats["observed_queries"], 0);
    assert_eq!(stats["jobs"], 0);

    fs::write(&path, "new preview").unwrap();
    session.command("files").unwrap();
    settle(&mut session);
    session.command("files.preview").unwrap();
    settle(&mut session);
    assert_eq!(preview_text(&session, source), "new preview");
    assert_eq!(session.client_state.focus, source);
    assert!(
        session
            .client_state
            .views
            .page(source)
            .previews
            .as_ref()
            .is_some()
    );
    let stats = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    );
    assert_eq!(stats["observed_queries"], 3);
}

#[test]
fn closing_one_git_view_keeps_the_other_views_requests_and_observations_alive() {
    let fixture = Fixture::new();
    let init = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&fixture.0)
        .status()
        .unwrap();
    assert!(init.success());
    fs::write(fixture.0.join("note.txt"), "git preview").unwrap();
    let mut session = fixture.session(&[]);
    session.command("git").unwrap();
    let source = session.client_state.focus;
    session.command("vsplit").unwrap();
    session.command("quit").unwrap();
    session.focus_view(source).unwrap();
    settle(&mut session);
    let target = session.preview_target(source).unwrap();
    let buffer = session.client_state.views[&target].location.buffer;
    let Buffer::PreviewDiff { diff, .. } = &session.buffers[&buffer] else {
        panic!("expected untracked diff")
    };
    assert_eq!(
        diff.raw.lines().skip(5).collect::<Vec<_>>(),
        [
            "@@ -0,0 +1 @@",
            "+git preview",
            "\\ No newline at end of file"
        ]
    );
    assert_eq!(selected_row(&session, source).id, "file:note.txt");
    session.command("new").unwrap();
    let stats = session.services.borrow_mut().call_script(
        &mut zess_services::ScriptJobs::default(),
        "service.stats",
        &json!({}),
    );
    assert_eq!(stats["observed_queries"], 0);
    assert_eq!(stats["watched_paths"], 0);
    assert_eq!(stats["jobs"], 0);
}
