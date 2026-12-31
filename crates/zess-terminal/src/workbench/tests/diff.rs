use std::{collections::HashMap, fmt::Write as _};

use unicode_width::UnicodeWidthStr;
use zess_git::{
    DiffSide, DiffSource, DiffTarget, FileDiff, GitDiff, IndexSnapshot, patch::PatchRow,
};
use zess_plugin::{
    CommandImplementation, HunkMotion, ItemSelection, PluginOutput, PluginRegistrar,
    PreviewContent, PreviewLayout, PreviewPane, ProjectDiffFoldCommand, Registry,
};
use zess_protocol::{
    ClientMessage,
    document::{DocumentRequest, DocumentSnapshot},
    resource::{
        GitComparison, GitComparisonDocument, GitComparisonOutcome, GitComparisonUnavailable,
        ProjectSymbol, ResourceEvent, ResourceRequest, ResourceUpdateKind, StagedHunk,
    },
};
use zess_ui::{Display, DisplayRow, Frame, MouseKind, Span, StyleColor, TextStyle};

use super::*;

mod bindings;
mod folding;
mod jumps;
mod layout;
mod lifecycle;
mod native;
mod navigation;
mod pending;
mod preview;
mod refresh;
mod selection;
mod split_deletion;
mod staging;

fn numbered_lines(label: &str, lines: impl IntoIterator<Item = usize>) -> String {
    let mut text = String::new();
    for line in lines {
        writeln!(text, "{label} {line:02}").unwrap();
    }
    text
}

fn command(workbench: &mut Workbench, state: &SessionSnapshot, name: &str) -> Vec<Effect> {
    let mut effects = Vec::new();
    workbench
        .native(name, Value::Null, state, &mut effects)
        .unwrap();
    workbench.page_effects(state, &mut effects).unwrap();
    effects
}

fn browser() -> (Workbench, SessionSnapshot) {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    let mut workbench = Workbench::default();
    workbench
        .apply_request(
            HostRequest::OpenBuffer {
                focus: false,
                kind: "review".into(),
                argument: Value::Null,
            },
            &state,
        )
        .unwrap();
    (workbench, state)
}

fn file(path: &str, raw: &str) -> FileDiff {
    FileDiff {
        target: DiffTarget {
            path: path.into(),
            original_path: None,
        },
        raw: raw.into(),
        rendered: None,
    }
}

fn publish(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    content: PreviewContent,
    focus: bool,
) {
    let id = "file";
    let subscription_id = workbench.pages.subscription().unwrap();
    let generation = workbench
        .pages
        .take_requests()
        .into_iter()
        .rev()
        .find_map(|message| match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::Subscribe {
                        subscription_id: id,
                        input,
                        ..
                    }
                    | ResourceRequest::Update {
                        subscription_id: id,
                        input,
                        ..
                    },
            } if id == subscription_id => Some(input.generation),
            _ => None,
        })
        .expect("expected the input for this preview publication");
    workbench
        .apply_resource(
            ResourceUpdate {
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: ResourceUpdateKind::default(),
                document_scoped: false,
                subscription_id,
                generation,
                metadata: None,
                document: None,
                output: PluginOutput {
                    display: Some(Display {
                        rows: vec![DisplayRow {
                            id: id.into(),
                            text: "selected file".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    selection: Some(ItemSelection {
                        primary: Some(id.into()),
                        selected: vec![id.into()],
                        anchor: Some(id.into()),
                    }),
                    requests: vec![HostRequest::PreviewGroup {
                        panes: vec![PreviewPane::View {
                            id: "unstaged".into(),
                            path: "working tree".into(),
                            content,
                            header: "Unstaged".into(),
                            loading: false,
                            key_scope: Some("git-diff".into()),
                        }],
                        layout: PreviewLayout::Rows,
                        focus,
                    }],
                    ..Default::default()
                },
            },
            state,
        )
        .unwrap();
}

fn git_diff(files: Vec<FileDiff>) -> PreviewContent {
    PreviewContent::GitDiff {
        diff: GitDiff {
            commit_parent: None,
            source: DiffSource::Changes {
                side: DiffSide::Unstaged,
            },
            files,
        },
    }
}

fn hit(frame: &Frame, marker: &str) -> (u16, u16) {
    for (row, line) in frame.rows.iter().enumerate() {
        let text = line
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>();
        if let Some(offset) = text.find(marker) {
            return (
                u16::try_from(text[..offset].width())
                    .expect("the fixture column fits the terminal width"),
                u16::try_from(row).expect("the fixture row fits the terminal height"),
            );
        }
    }
    panic!("expected a displayed row containing {marker:?}");
}

fn span_at(frame: &Frame, column: u16, row: u16) -> &Span {
    let mut end = 0;
    frame.rows[usize::from(row)]
        .spans
        .iter()
        .find(|span| {
            end += span.text.width();
            usize::from(column) < end
        })
        .expect("the rendered row should span the requested column")
}

fn diff_styles() -> HashMap<String, TextStyle> {
    let mut styles: HashMap<_, _> = [
        ("diff.filler", 235),
        ("diff.added", 22),
        ("diff.added.word", 28),
        ("diff.added.gutter", 29),
        ("diff.deleted", 52),
        ("diff.deleted.word", 88),
        ("diff.deleted.gutter", 124),
        ("diff.deleted.selected", 130),
    ]
    .into_iter()
    .map(|(role, index)| {
        (
            role.into(),
            TextStyle {
                background: Some(StyleColor::Indexed(index)),
                ..Default::default()
            },
        )
    })
    .collect();
    for (role, index) in [("added", 120), ("deleted", 217)] {
        styles.insert(
            role.into(),
            TextStyle {
                foreground: Some(StyleColor::Indexed(index)),
                ..TextStyle::default()
            },
        );
    }
    styles
}

fn assert_diff_gutter<'a>(frame: &'a Frame, column: u16, row: u16, role: &str) -> &'a Span {
    let number = span_at(frame, column - 1, row);
    assert!(number.text.trim().parse::<usize>().is_ok());

    let gap_column = column
        - u16::try_from(number.text.width()).expect("the fixture gutter fits the terminal width")
        - 1;
    let contrast = std::cell::RefCell::default();
    let terminal_row = crate::TerminalRow::new(
        Some(&frame.rows[usize::from(row)]),
        &frame.styles,
        &contrast,
    );
    let number_style = role.strip_prefix("diff.").unwrap();
    let foreground = crate::style::resolve_in(number_style, &frame.styles).foreground;
    let background = crate::style::resolve_in(role, &frame.styles).background;
    assert_eq!(terminal_row.style(number).foreground, foreground);
    for x in gap_column..column {
        assert_eq!(
            terminal_row.style(span_at(frame, x, row)).background,
            background,
            "line-number gutter column {x}"
        );
    }

    span_at(frame, gap_column - 1, row)
}

fn assert_diff_background(frame: &Frame, x: u16, y: u16, role: &str) {
    let contrast = std::cell::RefCell::default();
    let row = crate::TerminalRow::new(Some(&frame.rows[usize::from(y)]), &frame.styles, &contrast);
    let expected = crate::style::resolve_in(role, &frame.styles).background;
    assert!(expected.is_some());
    assert_eq!(
        row.style(span_at(frame, x, y)).background,
        expected,
        "{role} at ({x}, {y})"
    );
}

fn assert_solid_diff_line(frame: &Frame, text: &str, right: u16, role: &str) {
    let (column, row) = hit(frame, text);
    let contrast = std::cell::RefCell::default();
    let terminal_row = crate::TerminalRow::new(
        Some(&frame.rows[usize::from(row)]),
        &frame.styles,
        &contrast,
    );
    let gutter = assert_diff_gutter(frame, column, row, role);
    let body_style = crate::style::resolve_in(role, &frame.styles);
    assert!(body_style.background.is_some());
    let marker = terminal_row.style(gutter);
    assert_eq!(marker.background, body_style.background);
    assert!(marker.foreground.is_some());
    assert_ne!(marker.foreground, marker.background);
    for x in column..right {
        let cell = span_at(frame, x, row);
        let background = if x == column && cell.style == "selection" {
            crate::style::resolve_in("selection", &frame.styles).background
        } else {
            body_style.background
        };
        assert_eq!(
            terminal_row.style(cell).background,
            background,
            "column {x} of {text:?}"
        );
    }
}

fn mouse(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    frame: &Frame,
    kind: MouseKind,
    marker: &str,
) {
    let (column, row) = hit(frame, marker);
    workbench
        .mouse(
            &MouseEvent { kind, column, row },
            state,
            frame.width,
            frame.height,
        )
        .unwrap();
}

fn selected(frame: &Frame) -> Vec<String> {
    frame
        .rows
        .iter()
        .flat_map(|row| {
            let edges: Vec<_> = row
                .spans
                .iter()
                .enumerate()
                .filter_map(|(index, span)| (span.style == "diff.selection").then_some(index))
                .collect();
            assert_eq!(edges.len() % 2, 0);
            edges
                .as_chunks::<2>()
                .0
                .iter()
                .filter_map(|&[left, right]| {
                    let text = row.spans[left + 1..right]
                        .iter()
                        .filter(|span| {
                            !matches!(
                                span.style.as_str(),
                                "linenr" | "diff.added.gutter" | "diff.deleted.gutter"
                            ) && !matches!(
                                (span.style.as_str(), span.base_style.as_deref()),
                                ("added", Some("diff.added" | "diff.added.staged"))
                                    | ("deleted", Some("diff.deleted" | "diff.deleted.staged"))
                            )
                        })
                        .map(|span| span.text.as_str())
                        .collect::<String>();
                    let text = text.trim_end();
                    (!text.is_empty()).then(|| text.to_owned())
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

const REPLACEMENT: &str = concat!(
    "diff --git a/note.txt b/note.txt\n",
    "index 1111111..2222222 100644\n",
    "--- a/note.txt\n",
    "+++ b/note.txt\n",
    "@@ -1,2 +1,4 @@\n",
    " context\n",
    "-before\n",
    "+after\t\x1b\n",
    "+second addition\n",
    "+third addition\n",
);

fn project_diff_bindings(registry: &mut Registry<()>) {
    for command in [
        "git.diff.layout.split",
        "git.diff.layout.unified",
        "git.diff.layout.toggle",
    ] {
        registry.command(
            command,
            command,
            zess_plugin::CommandScope::focused(&["git-diff-layout"]),
            HostRequest::Action {
                name: command.into(),
                argument: Value::Null,
            },
        );
    }
    registry.binding(
        "git-diff-layout",
        "normal",
        &["space", "g", "s"],
        "git.diff.layout.split",
    );
    registry.binding(
        "git-diff-layout",
        "normal",
        &["space", "g", "v"],
        "git.diff.layout.toggle",
    );
    for (mode, key, name) in [
        ("normal", ":", "command-prompt"),
        ("prompt", "Enter", "prompt.submit"),
    ] {
        registry.register_action(
            name,
            name,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding("global", mode, &[key], name);
    }
    for fold in ProjectDiffFoldCommand::ALL {
        let command = fold.command_id();
        registry.command(
            &command,
            fold.description(),
            zess_plugin::CommandScope::focused(&["git-project-diff"]),
            HostRequest::Action {
                name: command.clone(),
                argument: Value::Null,
            },
        );
        registry.binding("git-project-diff", "normal", &fold.keys(), &command);
    }
    for command in ["git.project-diff.symbols", "git.project-diff.symbols.open"] {
        registry.command(
            command,
            command,
            zess_plugin::CommandScope::Workspace,
            HostRequest::Action {
                name: command.into(),
                argument: Value::Null,
            },
        );
    }
}

fn text_bindings(workbench: &mut Workbench) {
    let mut registry = Registry::<()>::default();
    for (key, command, scopes) in [
        (
            "a",
            "git.diff.stage-hunk",
            &["git-project-diff", "git-hunk-unstaged"][..],
        ),
        (
            "u",
            "git.diff.unstage-hunk",
            &["git-project-diff", "git-hunk-staged"],
        ),
        (
            "r",
            "git.diff.restore-hunk",
            &["git-hunk-unstaged", "git-hunk-overlap"],
        ),
    ] {
        registry.command(
            command,
            command,
            zess_plugin::CommandScope::focused(scopes),
            HostRequest::Action {
                name: command.into(),
                argument: Value::Null,
            },
        );
        for scope in scopes {
            for mode in ["normal", "select"] {
                registry.binding(scope, mode, &["space", "g", key], command);
            }
        }
    }
    registry.register_builtin_outline(());
    registry.buffer_command("outline.open", "Open symbol", "outline", "open");
    registry.buffer_command("outline.toggle", "Toggle children", "outline", "toggle");
    project_diff_bindings(&mut registry);
    for motion in HunkMotion::ALL {
        registry.register_action(
            motion.id(),
            motion.description(),
            zess_plugin::CommandScope::focused(&["git-diff-editor"]),
            CommandImplementation::Native,
        );
    }
    for mode in ["normal", "select"] {
        registry.binding("text", mode, &["space", "o"], "outline");
        for motion in HunkMotion::ALL {
            registry.binding("git-diff-editor", mode, &motion.keys(), motion.id());
        }
        for (scope, keys, command) in [
            ("text", &["h"][..], "move-left"),
            ("text", &["l"][..], "move-right"),
            ("text", &["j"][..], "move-down"),
            ("text", &["k"][..], "move-up"),
            ("text", &["Up"][..], "move-up"),
            ("text", &["Down"][..], "move-down"),
            ("text", &["v"][..], "select-mode"),
            ("text", &["g", "e"][..], "goto-file-end"),
            ("diff-text", &["g", "space"][..], "diff.edit-source"),
            ("text", &["m", "i"][..], "textobject-inside"),
            ("text", &["y"][..], "yank"),
            ("text", &["space", "y"][..], "yank-to-clipboard"),
            ("text", &["ctrl-y", "s"][..], "copy-symbol-name"),
            ("text", &["ctrl-y", "p"][..], "copy-relative-path"),
            ("text", &["ctrl-y", "l"][..], "copy-location"),
            (
                "git-diff-editor",
                &["g", "space"][..],
                "preview.open-source",
            ),
            (
                "git-diff-editor",
                &["space", "a"][..],
                "diff.apply-selection",
            ),
        ] {
            registry.register_action(
                command,
                command,
                zess_plugin::CommandScope::Workspace,
                CommandImplementation::Native,
            );
            registry.binding(scope, mode, keys, command);
        }
        registry.binding("git-sidebar", mode, &["space", "o"], "outline");
        registry.binding("outline", mode, &["Enter"], "outline.open");
        registry.binding("outline", mode, &["Tab"], "outline.toggle");
    }
    workbench.set_catalog(registry.binding_catalog());
}

fn modal_diff_bindings(workbench: &mut Workbench) {
    let mut registry = Registry::<()>::default();
    for (scope, mode, key, name) in [
        ("global", "normal", ":", "command-prompt"),
        ("global", "prompt", "Esc", "prompt.cancel"),
        ("global", "prompt", "Enter", "prompt.submit"),
        ("text", "normal", "i", "insert"),
        ("text", "normal", "v", "select-mode"),
        ("text", "normal", "Esc", "escape"),
        ("text", "select", "Esc", "escape"),
        ("text", "insert", "Esc", "escape"),
        ("diff", "normal", "Esc", "diff.cancel-range-selection"),
    ] {
        registry.register_action(
            name,
            name,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding(scope, mode, &[key], name);
    }
    registry.register_action(
        "quit",
        "Close",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.register_command_line("quit", "quit");
    registry.register_command_alias("q", "quit");
    workbench.set_catalog(registry.binding_catalog());
}

type ComparisonRead = (u64, u64, DiffSide, DiffTarget, Option<u64>);

fn comparison_reads(workbench: &Workbench) -> Vec<ComparisonRead> {
    workbench
        .pages
        .take_requests()
        .into_iter()
        .filter_map(|message| match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::Update {
                        subscription_id,
                        input,
                        event:
                            ResourceEvent::OpenGitComparison { side, target }
                            | ResourceEvent::OpenGitSymbol { side, target, .. },
                    },
            } => Some((subscription_id, input.generation, side, target, None)),
            ClientMessage::Resource {
                request:
                    ResourceRequest::ProjectComparison {
                        subscription_id,
                        request_id,
                        side,
                        target,
                    },
            } => Some((
                subscription_id,
                sidebar_generation(workbench),
                side,
                target,
                Some(request_id),
            )),
            _ => None,
        })
        .collect()
}

fn publish_git_update(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    subscription_id: u64,
    generation: u64,
    kind: ResourceUpdateKind,
    requests: Vec<HostRequest>,
    document: Option<PageDocument>,
) -> Vec<Effect> {
    workbench
        .apply_resource(
            ResourceUpdate {
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind,
                document_scoped: false,
                subscription_id,
                generation,
                metadata: None,
                document,
                output: PluginOutput {
                    requests,
                    ..Default::default()
                },
            },
            state,
        )
        .unwrap()
}

fn index_snapshot(path: &str, oid: &str, text: &str) -> IndexSnapshot {
    IndexSnapshot {
        staged: None,
        index: serde_json::from_value(json!({
            "index": "/repo/.git/index",
            "path": path,
            "entry": { "mode": "100644", "oid": oid },
        }))
        .unwrap(),
        text: text.into(),
    }
}

fn publish_comparison(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    read: &ComparisonRead,
    buffer_id: u64,
    comparison: GitComparison,
) {
    publish_comparison_outcome(
        workbench,
        state,
        read,
        GitComparisonOutcome::Document(GitComparisonDocument {
            buffer_id,
            comparison,
        }),
    );
}

fn publish_comparison_outcome(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    (subscription, generation, _, _, request_id): &ComparisonRead,
    outcome: GitComparisonOutcome,
) -> Vec<Effect> {
    let kind = match *request_id {
        Some(request_id) => ResourceUpdateKind::ProjectComparison {
            request_id,
            outcome,
        },
        None => ResourceUpdateKind::GitComparison(outcome),
    };
    publish_git_update(
        workbench,
        state,
        *subscription,
        *generation,
        kind,
        Vec::new(),
        None,
    )
}

fn sidebar_generation(workbench: &Workbench) -> u64 {
    let Some(CommandTarget::Page { input, .. }) =
        workbench.git.as_ref().unwrap().pages.command_target(None)
    else {
        panic!("expected a Git sidebar subscription");
    };
    input.generation
}

fn project_pane(workbench: &Workbench) -> DocumentPane {
    workbench
        .panes
        .as_ref()
        .unwrap()
        .panes()
        .into_iter()
        .find(|&pane| workbench.git_comparison_pane(pane))
        .unwrap()
}

fn document_column(workbench: &Workbench, frame: &Frame) -> usize {
    workbench
        .pane_rectangles(frame.width, frame.height)
        .into_iter()
        .find(|(pane, _)| !workbench.git_sidebar_pane(pane.view_id))
        .unwrap()
        .1
        .x
}

fn open_git_sidebar(workbench: &mut Workbench, state: &SessionSnapshot) -> (u64, u64) {
    command(workbench, state, "git.sidebar");
    let subscription = workbench
        .git
        .as_ref()
        .unwrap()
        .pages
        .subscription()
        .unwrap();
    (subscription, sidebar_generation(workbench))
}

fn publish_sidebar(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    subscription_id: u64,
    generation: u64,
    side: DiffSide,
    files: &[&str],
) {
    let (staged, unstaged) = match side {
        DiffSide::Staged => (files, &[][..]),
        DiffSide::Unstaged => (&[][..], files),
    };
    publish_project_sidebar(
        workbench,
        state,
        subscription_id,
        generation,
        git_worktree_snapshot(state, files, staged, unstaged),
        &[],
    );
}

fn git_sidebar_metadata() -> zess_protocol::resource::PageMetadata {
    use zess_plugin::PageDataSource;

    zess_protocol::resource::PageMetadata {
        view_id: 1,
        buffer_id: 1,
        options: json!({}),
        data_source: PageDataSource::WorktreeChanges,
    }
}

fn publish_project_sidebar(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    subscription_id: u64,
    generation: u64,
    snapshot: zess_git::GitWorktreeSnapshot,
    refreshed: &[&str],
) {
    let rows: Vec<_> = snapshot
        .entries
        .iter()
        .map(|entry| DisplayRow {
            id: format!("file:{}", entry.path),
            text: entry.path.clone(),
            ..DisplayRow::default()
        })
        .collect();
    let primary = rows.first().map(|row| row.id.clone());
    let metadata = git_sidebar_metadata();
    workbench
        .apply_resource(
            ResourceUpdate {
                subscription_id,
                generation,
                kind: ResourceUpdateKind::Page,
                document_scoped: false,
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                metadata: Some(metadata),
                document: None,
                output: PluginOutput {
                    git_worktree: Some(zess_git::GitWorktreeUpdate::Snapshot(snapshot)),
                    requests: if refreshed.is_empty() {
                        Vec::new()
                    } else {
                        vec![HostRequest::RefreshGitComparisons {
                            paths: Some(refreshed.iter().map(|&path| path.to_owned()).collect()),
                        }]
                    },
                    display: Some(Display {
                        rows,
                        ..Display::default()
                    }),
                    selection: Some(ItemSelection {
                        selected: primary.iter().cloned().collect(),
                        anchor: primary.clone(),
                        primary,
                    }),
                    ..PluginOutput::default()
                },
            },
            state,
        )
        .unwrap();
}

fn git_worktree_snapshot(
    state: &SessionSnapshot,
    files: &[&str],
    staged: &[&str],
    unstaged: &[&str],
) -> zess_git::GitWorktreeSnapshot {
    use zess_git::{
        GitEntry, GitLineCountPhase, GitStatusRevision, TrackedChange, WorktreeEntryStatus,
    };

    zess_git::GitWorktreeSnapshot {
        worktree: state.workspace_root.clone().into(),
        workspace: state.workspace_root.clone().into(),
        scan: GitStatusRevision::next(),
        entries: files
            .iter()
            .map(|path| GitEntry {
                path: (*path).into(),
                original_path: None,
                status: WorktreeEntryStatus::Tracked {
                    index: if staged.contains(path) {
                        TrackedChange::Modified
                    } else {
                        TrackedChange::Unmodified
                    },
                    worktree: if unstaged.contains(path) {
                        TrackedChange::Modified
                    } else {
                        TrackedChange::Unmodified
                    },
                },
                line_stats: None,
            })
            .collect(),
        path_warning: None,
        line_counts: GitLineCountPhase::Complete,
    }
}

fn git_stage_update(
    snapshot: zess_git::GitWorktreeSnapshot,
    base: Option<&zess_git::GitWorktreeSnapshot>,
) -> zess_git::GitStageUpdate {
    let delta = base.and_then(|base| snapshot.delta_from(base));
    zess_git::GitStageUpdate {
        worktree: snapshot.worktree,
        workspace: snapshot.workspace,
        scan: snapshot.scan,
        delta,
    }
}

fn project_frame_with_deletion_at_height(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    original: &str,
    height: u16,
) -> Frame {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_git_comparison();
        workbench.poll_git_jump(state).unwrap();
        let frame = workbench.render(state, 100, height).unwrap();
        if frame.rows.iter().any(|row| {
            row.spans.iter().any(|span| span.style == "deleted")
                && row
                    .spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
                    .contains(original)
        }) {
            return frame;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Git comparison did not finish"
        );
        std::thread::yield_now();
    }
}

fn project_frame_with_deletion(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    original: &str,
) -> Frame {
    project_frame_with_deletion_at_height(workbench, state, original, 12)
}

fn publish_project_file(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    read: &ComparisonRead,
    buffer_id: u64,
    baseline: &str,
    current: &str,
) {
    if read.2 == DiffSide::Staged {
        publish_index_blob(
            workbench,
            state,
            read,
            buffer_id,
            baseline,
            &index_snapshot(&read.3.path, &"a".repeat(40), current),
        );
    } else {
        publish_comparison(
            workbench,
            state,
            read,
            buffer_id,
            GitComparison::Unstaged {
                target: read.3.clone(),
                baseline: index_snapshot(&read.3.path, &"a".repeat(40), baseline),
            },
        );
        workbench.documents.requests();
        publish_project_snapshot(workbench, state, buffer_id, read.2, current);
    }
}

fn publish_index_blob(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    read: &ComparisonRead,
    buffer_id: u64,
    baseline: &str,
    index: &IndexSnapshot,
) {
    assert_eq!(read.2, DiffSide::Staged);
    publish_comparison(
        workbench,
        state,
        read,
        buffer_id,
        GitComparison::Staged {
            original_oid: "head".into(),
            staged_oid: index.index.blob_oid().unwrap_or_default().into(),
            target: read.3.clone(),
            baseline: baseline.into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    workbench.documents.requests();
    publish_project_snapshot(workbench, state, buffer_id, read.2, &index.text);
}

fn publish_staged_worktree(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    read: &ComparisonRead,
    buffer: u64,
    index: &str,
) -> ComparisonRead {
    assert_eq!(read.2, DiffSide::Unstaged);
    publish_project_file(workbench, state, read, buffer, index, index);
    workbench.render(state, 100, 12).unwrap();
    let [staged] = comparison_reads(workbench).try_into().unwrap();
    assert_eq!(staged.2, DiffSide::Staged);
    assert_eq!(staged.3.path, read.3.path);
    staged
}

fn request_explicit_index(workbench: &mut Workbench, state: &SessionSnapshot) -> ComparisonRead {
    let [live] = comparison_reads(workbench).try_into().unwrap();
    assert_eq!(live.2, DiffSide::Unstaged);
    command(workbench, state, "git.diff.show-staged");
    let [staged] = comparison_reads(workbench).try_into().unwrap();
    assert_eq!(staged.2, DiffSide::Staged);
    staged
}

fn publish_project_snapshot(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    buffer_id: u64,
    side: DiffSide,
    current: &str,
) {
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id,
                version: 1,
                modified: false,
                readonly: side == DiffSide::Staged,
                language: None,
                path: None,
                text: current.into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            state,
        )
        .unwrap();
}

fn show_project_file(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    read: &ComparisonRead,
    buffer_id: u64,
    baseline: &str,
    current: &str,
) {
    publish_project_file(workbench, state, read, buffer_id, baseline, current);
    project_frame_with_deletion(workbench, state, baseline.trim_end_matches('\n'));
}

fn editable_worktree_summary() -> zess_protocol::BufferSummary {
    zess_protocol::BufferSummary {
        id: 7,
        kind: BufferKind::Text {
            path: Some("note.txt".into()),
        },
        modified: false,
        deleted: false,
        language: LanguageCapabilities {
            format: true,
            code_action: true,
            ..LanguageCapabilities::default()
        },
        diagnostics: None,
    }
}

fn open_project_diff_for(files: &[&str]) -> (Workbench, SessionSnapshot) {
    let (workbench, state, _) = open_unstaged_project(files);
    (workbench, state)
}

fn open_unstaged_project(
    files: &[&str],
) -> (Workbench, SessionSnapshot, zess_git::GitWorktreeSnapshot) {
    let state = SessionSnapshot {
        editor_options: zess_plugin::EditorOptions {
            mouse: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let before = git_worktree_snapshot(&state, files, &[], files);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        before.clone(),
        &[],
    );
    (workbench, state, before)
}

fn show_folded_project_diff() -> (Workbench, SessionSnapshot) {
    let (mut workbench, state) = open_project_diff_for(&["review.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let context = numbered_lines("context", 1..=18);
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        &format!("old opening\n{context}old closing"),
        &format!("new opening\nnew line\n{context}new closing"),
    );
    project_frame_with_deletion(&mut workbench, &state, "old opening");
    command(&mut workbench, &state, "focus-right");

    (workbench, state)
}

fn assert_fold_marker(workbench: &Workbench, frame: &Frame) -> u16 {
    let (row, spans, index) = frame
        .rows
        .iter()
        .enumerate()
        .find_map(|(row, line)| {
            let index = line
                .spans
                .iter()
                .position(|span| span.style == "linenr" && span.text == "+")?;
            Some((row, &line.spans, index))
        })
        .expect("the folded diff should have a marker in its gutter");
    assert_eq!(
        zess_ui::spans_width(&spans[..index]),
        document_column(workbench, frame)
    );
    assert!(
        spans[index + 1..]
            .iter()
            .all(|span| span.text.trim().is_empty())
    );
    u16::try_from(row).expect("the fold marker fits in the terminal")
}

fn open_two_file_project_diff() -> (Workbench, SessionSnapshot) {
    let state = SessionSnapshot {
        buffers: vec![zess_protocol::BufferSummary {
            id: 8,
            kind: BufferKind::Text { path: None },
            modified: false,
            deleted: false,
            language: zess_protocol::LanguageCapabilities::default(),
            diagnostics: None,
        }],
        styles: diff_styles(),
        editor_options: zess_plugin::EditorOptions {
            mouse: true,
            scroll_lines: 4,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["alpha.txt", "beta.txt"],
    );

    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(alpha.3.path, "alpha.txt");
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha base\n",
        "alpha live\n",
    );
    workbench.render(&state, 100, 12).unwrap();
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(beta.3.path, "beta.txt");
    show_project_file(
        &mut workbench,
        &state,
        &beta,
        8,
        "beta base\n",
        "beta live\nbeta symbol\n",
    );

    (workbench, state)
}

fn assert_inline_diff(frame: &Frame, prefix: &str, word: &str, role: &str) {
    let (column, row) = hit(frame, &format!("{prefix}{word}"));
    let word_start = column + u16::try_from(prefix.width()).expect("the prefix fits in the frame");
    let marker = assert_diff_gutter(frame, column, row, role);
    let contrast = std::cell::RefCell::default();
    let terminal = crate::TerminalRow::new(
        Some(&frame.rows[usize::from(row)]),
        &frame.styles,
        &contrast,
    );
    let line = crate::style::resolve_in(role, &frame.styles).background;
    let changed = crate::style::resolve_in(&format!("{role}.word"), &frame.styles).background;
    assert!(line.is_some() && changed.is_some());
    assert_ne!(line, changed);
    assert_eq!(terminal.style(marker).background, line);
    assert_eq!(
        terminal.style(span_at(frame, column + 1, row)).background,
        line
    );
    assert_eq!(
        terminal.style(span_at(frame, word_start, row)).background,
        changed
    );
}

fn restore_project(
    workbench: &Workbench,
    state: &mut SessionSnapshot,
    files: &[&str],
) -> Workbench {
    state.buffers.push(zess_protocol::BufferSummary {
        id: 7,
        kind: BufferKind::Text { path: None },
        modified: false,
        deleted: false,
        language: zess_protocol::LanguageCapabilities::default(),
        diagnostics: None,
    });
    let saved = workbench.workspace_view(state);
    let mut restored = Workbench::default();
    restored.restore(&saved, state).unwrap();
    let subscription = restored.git.as_ref().unwrap().pages.subscription().unwrap();
    let generation = sidebar_generation(&restored);
    publish_sidebar(
        &mut restored,
        state,
        subscription,
        generation,
        DiffSide::Unstaged,
        files,
    );
    restored
}

fn project_diff_with_collapsed_sidebar_directory() -> (Workbench, SessionSnapshot) {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    state.editor_options.scroll_lines = 4;
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription_id, generation) = open_git_sidebar(&mut workbench, &state);
    let metadata = zess_protocol::resource::PageMetadata {
        ..git_sidebar_metadata()
    };
    workbench
        .apply_resource(
            ResourceUpdate {
                subscription_id,
                generation,
                kind: ResourceUpdateKind::Page,
                document_scoped: false,
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                metadata: Some(metadata),
                document: None,
                output: PluginOutput {
                    display: Some(Display::default()),
                    git_worktree: Some(zess_git::GitWorktreeUpdate::Snapshot(
                        git_worktree_snapshot(
                            &state,
                            &["a/alpha.txt", "z/beta.txt"],
                            &[],
                            &["a/alpha.txt", "z/beta.txt"],
                        ),
                    )),
                    ..PluginOutput::default()
                },
            },
            &state,
        )
        .unwrap();
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(alpha.3.path, "a/alpha.txt");
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha base\n",
        "alpha live\n",
    );
    workbench.render(&state, 100, 12).unwrap();
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(beta.3.path, "z/beta.txt");
    show_project_file(
        &mut workbench,
        &state,
        &beta,
        8,
        "beta base\n",
        "beta live\n",
    );

    command(&mut workbench, &state, "data.move-down");
    assert!(
        workbench
            .git
            .as_mut()
            .unwrap()
            .pages
            .git_tree_command("git.sidebar.left")
    );
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("directory:z")
    );
    (workbench, state)
}

fn workbench_with_a_modified_document() -> (Workbench, SessionSnapshot, DocumentPane) {
    let pane = DocumentPane {
        view_id: 1,
        buffer_id: 7,
    };
    let path = "/repo/note.txt";
    let state = SessionSnapshot {
        workspace_root: "/repo".into(),
        buffers: vec![zess_protocol::BufferSummary {
            id: pane.buffer_id,
            kind: BufferKind::Text {
                path: Some(path.into()),
            },
            modified: false,
            deleted: false,
            language: zess_protocol::LanguageCapabilities::default(),
            diagnostics: None,
        }],
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(pane.view_id, pane.buffer_id)),
        ..Default::default()
    };
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "git.sidebar",
        "Toggle Git sidebar",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    workbench.set_catalog(registry.binding_catalog());
    workbench.documents.open(pane.buffer_id);
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: pane.buffer_id,
                version: 1,
                modified: false,
                readonly: false,
                language: None,
                path: Some(path.into()),
                text: "worktree\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    (workbench, state, pane)
}

fn wait_for_file_gutter(workbench: &mut Workbench, state: &SessionSnapshot, pane: DocumentPane) {
    workbench.poll_syntax();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while workbench
        .git_gutter_lines(pane, state)
        .is_none_or(|changes| !changes.ready(workbench.documents.text(pane.buffer_id).unwrap()))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "expected the current worktree comparison"
        );
        std::thread::yield_now();
        workbench.poll_syntax();
    }
}

fn standalone_staged_comparison(text: &str) -> (Workbench, SessionSnapshot) {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_git_update(
        &mut workbench,
        &state,
        subscription,
        generation,
        ResourceUpdateKind::Page,
        vec![HostRequest::Action {
            name: "git.open-comparison".into(),
            argument: json!({ "side": "staged", "path": "note.txt" }),
        }],
        None,
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &read, 8, "before\n", text);
    (workbench, state)
}

fn open_commit_message(workbench: &mut Workbench, state: &mut SessionSnapshot) {
    let path = ".git/COMMIT_EDITMSG";
    state.buffers.push(zess_protocol::BufferSummary {
        id: 9,
        kind: BufferKind::Text {
            path: Some(path.into()),
        },
        modified: false,
        deleted: false,
        language: zess_protocol::LanguageCapabilities::default(),
        diagnostics: None,
    });
    assert!(workbench.open_file_layer(9, state, VecDeque::new()));
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 9,
                version: 1,
                modified: false,
                readonly: false,
                language: None,
                path: Some(path.into()),
                text: "Commit subject\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            state,
        )
        .unwrap();
    hit(&workbench.render(state, 100, 12).unwrap(), "Commit subject");
    assert!(!workbench.git_sidebar_focused());
}

fn write_and_quit_commit_message(workbench: &mut Workbench, state: &SessionSnapshot) {
    for action in ["write", "write-quit"] {
        assert!(command(workbench, state, action).is_empty());
        let requests = workbench.documents.requests();
        let [
            DocumentRequest::Save {
                buffer_id: 9,
                sequence,
                version,
                path: None,
            },
        ] = requests.as_slice()
        else {
            panic!("expected a save of the commit message");
        };
        let effects = workbench
            .apply_document(
                DocumentEvent::Saved {
                    buffer_id: 9,
                    sequence: *sequence,
                    version: *version,
                },
                state,
            )
            .unwrap();
        if action == "write" {
            assert!(effects.is_empty());
        } else {
            assert!(matches!(
                effects.as_slice(),
                [Effect::Command(CommandAction::ClosePageDocument {
                    buffer_id: 9,
                    force: false
                })]
            ));
        }
    }
    workbench.page_document_closed(9);
}
