use std::{collections::HashMap, fmt::Write as _, path::PathBuf};

use unicode_width::UnicodeWidthStr;
use zess_git::{
    DiffSide, DiffSource, DiffTarget, FileDiff, GitDiff, IndexSnapshot, RenderedDiff,
    patch::PatchRow,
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
        PagePatch, ProjectSymbol, ResourceEvent, ResourceRequest, ResourceUpdateKind, StagedHunk,
    },
};
use zess_ui::{Display, DisplayRow, Frame, MouseKind, Span, StyleColor, TextStyle};

use super::*;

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
                kind: "git".into(),
                argument: Value::Null,
            },
            &state,
        )
        .unwrap();
    (workbench, state)
}

fn file(path: &str, raw: &str, rendered: Option<&str>) -> FileDiff {
    FileDiff {
        target: DiffTarget {
            path: path.into(),
            original_path: None,
        },
        raw: raw.into(),
        rendered: rendered.map(|text| RenderedDiff {
            file_header: false,
            text: text.into(),
            repository_root: PathBuf::new(),
        }),
    }
}

fn publish(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    content: PreviewContent,
    focus: bool,
) {
    publish_file(workbench, state, content, focus, "file");
}

fn publish_file(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    content: PreviewContent,
    focus: bool,
    id: &str,
) {
    let (side, path, header) = match &content {
        PreviewContent::GitDiff { diff }
            if diff.source
                == (DiffSource::Changes {
                    side: DiffSide::Staged,
                }) =>
        {
            (DiffSide::Staged, "index", "Staged")
        }
        _ => (DiffSide::Unstaged, "working tree", "Unstaged"),
    };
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
                patch_revision: Some(7),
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
                            id: side.as_str().into(),
                            path: path.into(),
                            content,
                            header: header.into(),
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
    let terminal_row = crate::TerminalRow::new(Some(&frame.rows[usize::from(row)]), &frame.styles);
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

fn assert_solid_diff_line(frame: &Frame, text: &str, right: u16, role: &str) {
    let (column, row) = hit(frame, text);
    let terminal_row = crate::TerminalRow::new(Some(&frame.rows[usize::from(row)]), &frame.styles);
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
                                ("added", Some("diff.added")) | ("deleted", Some("diff.deleted"))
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

fn patch(workbench: &mut Workbench, state: &SessionSnapshot) -> PagePatch {
    let effects = command(workbench, state, "diff.apply-selection");
    let [
        Effect::Command(CommandAction::ApplyPagePatch {
            subscription_id,
            request,
        }),
    ] = effects.as_slice()
    else {
        for effect in &effects {
            if let Effect::Notice(message) = effect {
                panic!("{message}");
            }
        }
        panic!("expected exactly one patch command");
    };
    assert_eq!(Some(*subscription_id), workbench.pages.subscription());
    assert_eq!(request.revision, 7);
    assert_eq!(request.side, DiffSide::Unstaged);
    request.clone()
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
    for (command, action) in [
        ("git.diff.layout.split", "git.diff.layout.split"),
        ("git.diff.layout.unified", "git.diff.layout.unified"),
        ("git.diff.layout.toggle", "git-diff.toggle-layout"),
    ] {
        registry.command(
            command,
            command,
            zess_plugin::CommandScope::focused(&["git-diff-layout"]),
            HostRequest::Action {
                name: action.into(),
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
                name: fold.action_id(),
                argument: Value::Null,
            },
        );
        registry.binding("git-project-diff", "normal", &fold.keys(), &command);
    }
    for (command, action) in [
        ("git.project-diff.symbols", "git-project-symbols"),
        ("git.project-diff.symbols.open", "git-project-symbols.open"),
    ] {
        registry.command(
            command,
            command,
            zess_plugin::CommandScope::Workspace,
            HostRequest::Action {
                name: action.into(),
                argument: Value::Null,
            },
        );
    }
}

fn text_bindings(workbench: &mut Workbench) {
    let mut registry = Registry::<()>::default();
    registry.command(
        "git.diff.stage-hunk",
        "Stage Git hunk",
        zess_plugin::CommandScope::focused(&["git-preview-unstaged"]),
        HostRequest::Action {
            name: "git-diff.stage-hunk".into(),
            argument: Value::Null,
        },
    );
    registry.binding(
        "git-preview-unstaged",
        "normal",
        &["space", "g", "a"],
        "git.diff.stage-hunk",
    );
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
        registry.binding(
            "git-selection-unstaged",
            mode,
            &["space", "g", "a"],
            "diff.apply-selection",
        );
        registry.binding(
            "git-selection-staged",
            mode,
            &["space", "g", "u"],
            "diff.apply-selection",
        );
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
            ("text", &["m", "i"][..], "textobject-inside"),
            ("text", &["y"][..], "yank"),
            ("text", &["space", "y"][..], "yank-to-clipboard"),
            ("text", &["ctrl-y", "s"][..], "copy-symbol-name"),
            ("text", &["ctrl-y", "p"][..], "copy-relative-path"),
            (
                "text",
                &["ctrl-y", "l"][..],
                "copy-relative-path-with-location",
            ),
            ("diff-formatted", &["space", "t"][..], "diff.toggle-text"),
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
        registry.binding("text", mode, &["space", "s"], "outline");
        registry.binding("git-sidebar", mode, &["space", "s"], "outline");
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

#[test]
fn the_bound_git_command_determines_which_buffer_opens() {
    for supported in [false, true] {
        let mut registry = Registry::<()>::default();
        registry.register_action(
            "git",
            "Open Git",
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Request(HostRequest::OpenBuffer {
                focus: false,
                kind: "git".into(),
                argument: json!({}),
            }),
        );
        registry.binding(
            "global",
            "normal",
            &["space", "g", "g"],
            if supported { "git.sidebar" } else { "git" },
        );
        if supported {
            registry.register_action(
                "git.sidebar",
                "Toggle Git sidebar",
                zess_plugin::CommandScope::Workspace,
                CommandImplementation::Native,
            );
            registry.binding("global", "normal", &["F5"], "git");
        }
        let mut workbench = Workbench::default();
        workbench.set_catalog(registry.binding_catalog());
        let state = SessionSnapshot::default();
        for key in ["space", "g", "g"] {
            workbench.key(key, &state, 100).unwrap();
        }
        let kind = if supported { "git-sidebar" } else { "git" };
        assert!(
            workbench
                .pages
                .take_requests()
                .into_iter()
                .any(|message| matches!(
                    message,
                    ClientMessage::Resource { request: ResourceRequest::Subscribe { source, .. } }
                        if source.kind.as_str() == kind
                ))
        );
        if supported {
            assert!(workbench.git_sidebar_focused());
            for key in ["space", "g", "g"] {
                workbench.key(key, &state, 100).unwrap();
            }
            assert_eq!(workbench.editor_area(100, 18).x, 0);
            workbench.key("F5", &state, 100).unwrap();
            assert_eq!(workbench.pages.kind(), Some("git"));
        }
    }
}

#[test]
fn opening_a_buffer_can_transfer_focus_from_the_sidebar() {
    for focus in [false, true] {
        let state = SessionSnapshot::default();
        let mut workbench = Workbench::default();
        let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
        publish_sidebar(
            &mut workbench,
            &state,
            subscription,
            generation,
            DiffSide::Unstaged,
            &["src/main.rs"],
        );
        assert!(workbench.git_sidebar_focused());
        workbench
            .apply_request(
                HostRequest::OpenBuffer {
                    kind: "git-history".into(),
                    argument: json!({}),
                    focus,
                },
                &state,
            )
            .unwrap();
        assert_eq!(workbench.pages.kind(), Some("git-history"));
        assert_eq!(workbench.git_sidebar_focused(), !focus);
        assert!(workbench.editor_area(100, 18).x > 0);
    }
}

#[test]
fn git_sidebar_fits_wide_file_labels_while_leaving_room_for_the_editor() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench::default();
    command(&mut workbench, &state, "git.sidebar");
    let (subscription_id, generation) = workbench
        .pages
        .take_requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::Subscribe {
                        subscription_id,
                        input,
                        ..
                    },
            } => Some((subscription_id, input.generation)),
            _ => None,
        })
        .unwrap();
    let path = format!("src/{}.rs", "文".repeat(15));
    workbench
        .apply_resource(
            ResourceUpdate {
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: ResourceUpdateKind::Page,
                document_scoped: false,
                subscription_id,
                generation,
                metadata: None,
                document: None,
                patch_revision: None,
                output: PluginOutput {
                    display: Some(Display {
                        rows: vec![DisplayRow {
                            id: format!("file:{path}"),
                            text: path.clone(),
                            prefix: vec![zess_ui::Span {
                                base_style: None,
                                text: "M ".into(),
                                style: "modified".into(),
                            }],
                            style: "modified".into(),
                            depth: 1,
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
            &state,
        )
        .unwrap();

    let frame = workbench.render(&state, 100, 18).unwrap();
    let file_row = frame.rows[0]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    assert!(file_row.starts_with(&format!("  M {path}│")));

    let frame = workbench.render(&state, 50, 18).unwrap();
    let file_row = frame.rows[0]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    let (sidebar, _) = file_row.split_once('│').unwrap();
    assert!(sidebar.starts_with("  M src/文"));
    assert!(sidebar.width() < usize::from(frame.width) / 2);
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
                patch_revision: None,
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

fn git_file_metadata(
    workbench: &Workbench,
    subscription_id: u64,
) -> zess_protocol::resource::PageMetadata {
    use zess_plugin::{GitFilePage, ItemFilterDomain, PageCachePolicy};

    let git_sidebar = workbench
        .git
        .as_ref()
        .is_some_and(|git| git.pages.subscription() == Some(subscription_id));
    let file_page = if git_sidebar {
        GitFilePage::Sidebar
    } else {
        GitFilePage::Changes
    };
    zess_protocol::resource::PageMetadata {
        view_id: 1,
        buffer_id: 1,
        options: json!({}),
        cache_policy: PageCachePolicy::GitFiles(file_page),
        item_filter_domain: ItemFilterDomain::WorkspacePath,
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
    let metadata = git_file_metadata(workbench, subscription_id);
    workbench
        .apply_resource(
            ResourceUpdate {
                subscription_id,
                generation,
                kind: ResourceUpdateKind::Page,
                document_scoped: false,
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                metadata: Some(metadata),
                patch_revision: None,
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

#[test]
fn submitting_the_git_layout_alias_targets_the_focused_sidebar() {
    let mut registry = Registry::<()>::default();
    registry.scoped_buffer_command(
        "git.files.toggle-layout",
        "",
        zess_plugin::CommandScope::Buffer(vec!["git".into(), "git-sidebar".into()]),
        "git",
        "toggle-view",
    );
    registry.command_alias("git.toggle-view", "git.files.toggle-layout");
    registry.buffer_command(
        "git.sidebar.toggle-layout",
        "",
        "git-sidebar",
        "toggle-layout",
    );
    for (mode, key, action) in [
        ("normal", ":", "command-prompt"),
        ("prompt", "Enter", "prompt.submit"),
    ] {
        registry.register_action(
            action,
            "",
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding("global", mode, &[key], action);
    }
    let state = SessionSnapshot::default();
    let mut workbench = Workbench::default();
    workbench.set_catalog(registry.binding_catalog());
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["src/main.rs"],
    );

    workbench.key(":", &state, 100).unwrap();
    workbench.paste("git.toggle-view", &state).unwrap();
    let effects = workbench.key("Enter", &state, 100).unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::Command(CommandAction::Invoke {
            name,
            target: CommandTarget::Page { subscription_id, .. },
            ..
        })] if name == "git.sidebar.toggle-layout" && *subscription_id == subscription
    ));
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
    let (_, _, side, target, _) = read;
    let comparison = match side {
        DiffSide::Staged => GitComparison::Staged {
            target: target.clone(),
            baseline: baseline.into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
        DiffSide::Unstaged => GitComparison::Unstaged {
            target: target.clone(),
            baseline: index_snapshot(&target.path, &"a".repeat(40), baseline),
        },
    };
    publish_comparison(workbench, state, read, buffer_id, comparison);
    workbench.documents.requests();
    publish_project_snapshot(workbench, state, buffer_id, *side, current);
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

#[test]
fn project_diff_shows_loading_for_each_buffer_until_its_first_snapshot() {
    use std::time::{Duration, Instant};

    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let pane = project_pane(&workbench);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    let render = |workbench: &mut Workbench, at| {
        let mut frame = Frame {
            width: 80,
            height: 6,
            rows: vec![zess_ui::FrameRow::default(); 6],
            ..Default::default()
        };
        let area = PreviewArea {
            x: 0,
            y: 0,
            width: 80,
            height: 6,
        };
        workbench.statuslines.begin_frame(at);
        assert!(workbench.render_git_comparison(pane, &mut frame, area, true, &state));
        workbench.statuslines.finish_frame();
        frame
    };
    let indicators = |frame: &Frame| {
        frame
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.spans
                    .iter()
                    .any(|span| span.style == "status" && span.text.trim() == "…")
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>()
    };
    let start_read = |workbench: &mut Workbench, request: &ComparisonRead, buffer_id| {
        let target = &request.3;
        publish_comparison(
            workbench,
            &state,
            request,
            buffer_id,
            GitComparison::Unstaged {
                target: target.clone(),
                baseline: index_snapshot(&target.path, &"a".repeat(40), "base\n"),
            },
        );
        assert_eq!(
            workbench.documents.requests(),
            [DocumentRequest::Read { buffer_id }]
        );
    };

    let later = Instant::now() + Duration::from_secs(1);
    let frame = render(&mut workbench, later);
    assert_eq!(hit(&frame, "alpha.txt").1, 0);
    assert!(indicators(&frame).is_empty());

    let before = Instant::now();
    start_read(&mut workbench, &alpha, 7);
    let after = Instant::now();
    assert!(indicators(&render(&mut workbench, before)).is_empty());
    let deadline = before
        + workbench
            .statuslines
            .loading_poll_timeout(before, Duration::from_secs(1));
    assert!(
        (before + Duration::from_millis(200)..=after + Duration::from_millis(200))
            .contains(&deadline)
    );
    assert!(workbench.statuslines.loading_due(deadline));
    assert_eq!(indicators(&render(&mut workbench, deadline)), [1]);

    command(&mut workbench, &state, "data.move-down");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(beta.3.path, "beta.txt");
    let frame = render(&mut workbench, later);
    assert_eq!(hit(&frame, "beta.txt").1, 0);
    assert!(indicators(&frame).is_empty());
    start_read(&mut workbench, &beta, 8);
    command(&mut workbench, &state, "data.move-up");
    let later = Instant::now() + Duration::from_secs(1);
    assert_eq!(indicators(&render(&mut workbench, later)), [1, 3]);

    publish_project_snapshot(&mut workbench, &state, 8, beta.2, "beta live\n");
    let frame = render(&mut workbench, later);
    hit(&frame, "beta live");
    assert_eq!(indicators(&frame), [1]);

    publish_project_snapshot(&mut workbench, &state, 7, alpha.2, "alpha live\n");
    let frame = render(&mut workbench, later);
    hit(&frame, "alpha live");
    assert!(indicators(&frame).is_empty());
}

#[test]
fn reconnecting_project_diff_refreshes_the_active_file_before_pending_prefetches() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Staged,
        &["alpha.txt", "beta.txt"],
    );
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha base\n",
        "alpha staged\n",
    );
    let [prefetch] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(prefetch.3.path, "beta.txt");

    workbench.reconnect_git_sidebar();
    let [reconnected] = comparison_reads(&workbench).try_into().unwrap();
    assert_ne!(reconnected.0, subscription);
    assert_eq!(reconnected.2, DiffSide::Staged);
    assert_eq!(reconnected.3, alpha.3);

    publish_comparison(
        &mut workbench,
        &state,
        &prefetch,
        8,
        GitComparison::Staged {
            target: prefetch.3.clone(),
            baseline: "beta base\n".into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    hit(&frame, "alpha.txt");
    assert!(
        !frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| { span.text.contains("alpha base") || span.text.contains("alpha staged") })
    );
    assert!(workbench.documents.text(7).is_none());
    assert!(workbench.documents.requests().is_empty());

    show_project_file(
        &mut workbench,
        &state,
        &reconnected,
        9,
        "fresh alpha base\n",
        "fresh alpha staged\n",
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert!(hit(&frame, "fresh alpha base").1 < hit(&frame, "fresh alpha staged").1);
    assert_eq!(project_pane(&workbench).buffer_id, 9);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
}

#[test]
fn project_diff_prefetches_past_cached_files_in_scroll_order() {
    let (mut workbench, mut state) =
        open_project_diff_for(&["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]);
    state.editor_options.scroll_lines = 4;
    workbench.set_terminal_focused(false);
    comparison_reads(&workbench);
    command(&mut workbench, &state, "data.move-down");
    let [above] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(above.3.path, "b.txt");
    command(&mut workbench, &state, "data.move-down");
    let [middle] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(middle.3.path, "c.txt");

    let additions = numbered_lines("added line", 0..13);
    publish_project_file(
        &mut workbench,
        &state,
        &middle,
        7,
        "middle old\n",
        &format!("middle current\n{additions}"),
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "middle old");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "middle current",
    );
    command(&mut workbench, &state, "focus-right");
    let before = workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());

    workbench.set_terminal_focused(true);
    workbench.render(&state, 100, 12).unwrap();
    let [below] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(below.3.path, "d.txt");
    workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());

    publish_project_file(
        &mut workbench,
        &state,
        &below,
        8,
        "below old\n",
        "below current\n",
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let reads = loop {
        workbench.poll_git_comparison();
        workbench.render(&state, 100, 12).unwrap();
        let reads = comparison_reads(&workbench);
        if !reads.is_empty() {
            break reads;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Expected another comparison request after loading d.txt"
        );
        std::thread::yield_now();
    };
    let [next] = reads.try_into().unwrap();
    assert_eq!(next.3.path, "e.txt");
    publish_comparison_outcome(
        &mut workbench,
        &state,
        &next,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());
    publish_project_file(
        &mut workbench,
        &state,
        &above,
        9,
        "above old\n",
        "above current\n",
    );
    let after = workbench.render(&state, 100, 12).unwrap();

    assert!(comparison_reads(&workbench).is_empty());
    assert_eq!(hit(&after, "added line 05"), hit(&before, "added line 05"));
    assert_eq!(after.cursor, before.cursor);
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert!(!workbench.git_sidebar_focused());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:c.txt")
    );
}

#[test]
fn project_diff_reserves_a_read_for_navigation_and_retries_the_latest_selection() {
    let (mut workbench, state) = open_project_diff_for(&["a", "b", "c", "d", "e"]);
    workbench.render(&state, 100, 20).unwrap();
    let [first, second, third] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(
        [
            first.3.path.as_str(),
            second.3.path.as_str(),
            third.3.path.as_str()
        ],
        ["a", "b", "c"]
    );
    for _ in 0..3 {
        command(&mut workbench, &state, "data.move-down");
    }
    let [fourth] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(fourth.3.path, "d");
    command(&mut workbench, &state, "data.move-down");
    workbench.render(&state, 100, 20).unwrap();
    assert!(comparison_reads(&workbench).is_empty());

    publish_project_file(&mut workbench, &state, &third, 9, "old c\n", "new c\n");
    let [selected] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(selected.3.path, "e");
    show_project_file(&mut workbench, &state, &selected, 11, "old e\n", "new e\n");
    assert_eq!(project_pane(&workbench).buffer_id, 11);
}

#[test]
fn refreshing_one_project_file_discards_only_its_stale_comparison() {
    let (mut workbench, state) = open_project_diff_for(&["a", "b"]);
    workbench.render(&state, 100, 12).unwrap();
    let [a, b] = comparison_reads(&workbench).try_into().unwrap();
    workbench.invalidate_git_sidebar_comparison(Some(&["a".into()]));
    workbench.render(&state, 100, 12).unwrap();
    let [replacement] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(replacement.3.path, "a");
    assert_ne!(a.4, replacement.4);

    publish_project_file(&mut workbench, &state, &b, 8, "old b\n", "new b\n");
    publish_comparison(
        &mut workbench,
        &state,
        &a,
        9,
        GitComparison::Unstaged {
            target: a.3.clone(),
            baseline: index_snapshot("a", "stale", "stale a\n"),
        },
    );
    assert!(workbench.documents.requests().is_empty());
    show_project_file(
        &mut workbench,
        &state,
        &replacement,
        7,
        "old a\n",
        "new a\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "old b");
    hit(&frame, "old a");
    assert_eq!(project_pane(&workbench).buffer_id, 7);
}

#[test]
fn selecting_project_diff_files_keeps_pending_prefetches() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["a.txt", "b.txt", "c.txt"],
    );
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    let additions = "added line\n".repeat(14);
    publish_project_file(
        &mut workbench,
        &state,
        &first,
        7,
        "first old\n",
        &format!("first current\n{additions}"),
    );
    workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());
    project_frame_with_deletion(&mut workbench, &state, "first old");
    let [prefetch] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(prefetch.3.path, "b.txt");

    command(&mut workbench, &state, "data.move-down");
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:b.txt")
    );
    assert!(comparison_reads(&workbench).is_empty());
    command(&mut workbench, &state, "data.move-down");
    let [selected] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(selected.3.path, "c.txt");
    assert_ne!(selected.4, prefetch.4);

    show_project_file(
        &mut workbench,
        &state,
        &selected,
        9,
        "selected old\n",
        "selected current\n",
    );
    publish_project_file(
        &mut workbench,
        &state,
        &prefetch,
        8,
        "prefetched old\n",
        "prefetched current\n",
    );
    assert_eq!(project_pane(&workbench).buffer_id, 9);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:c.txt")
    );
    command(&mut workbench, &state, "data.move-up");
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    assert!(comparison_reads(&workbench).is_empty());
}

fn open_project_diff_for(files: &[&str]) -> (Workbench, SessionSnapshot) {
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
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        files,
    );
    (workbench, state)
}

#[test]
fn scrolling_down_keeps_loaded_rows_visible_until_the_next_diff_arrives() {
    let (mut workbench, mut state) = open_project_diff_for(&["alpha.txt", "beta.txt", "gamma.txt"]);
    state.editor_options.scroll_lines = 40;
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "original",
        numbered_lines("alpha", 0..30).trim_end(),
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "original");
    assert!(comparison_reads(&workbench).is_empty());
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha 00",
    );
    let blocked = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&blocked, "alpha 29").1, 7);
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(beta.3.path, "beta.txt");
    mouse(
        &mut workbench,
        &state,
        &blocked,
        MouseKind::ScrollDown,
        "alpha 29",
    );
    let waiting = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&waiting, "alpha 29").1, 7);
    assert!(comparison_reads(&workbench).is_empty());

    publish_project_file(&mut workbench, &state, &beta, 8, "beta old", "beta new");
    let ready = project_frame_with_deletion(&mut workbench, &state, "beta old");
    assert_eq!(hit(&ready, "alpha 29").1, 7);
    assert_eq!(hit(&ready, "beta old").1, 9);
    state.editor_options.scroll_lines = 1;
    mouse(
        &mut workbench,
        &state,
        &ready,
        MouseKind::ScrollDown,
        "alpha 29",
    );
    let resumed = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&resumed, "beta new").1, 9);
}

#[test]
fn scrolling_up_prefetches_the_previous_diff_and_stops_at_the_loaded_header() {
    let (mut workbench, mut state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    workbench.set_terminal_focused(false);
    comparison_reads(&workbench);
    command(&mut workbench, &state, "data.move-down");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &beta,
        7,
        "beta old",
        &numbered_lines("beta", 0..30),
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "beta old");
    state.editor_options.scroll_lines = 8;
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "beta 00",
    );
    let down = workbench.render(&state, 100, 12).unwrap();
    assert!(comparison_reads(&workbench).is_empty());
    workbench.invalidate_git_sidebar_comparison(Some(&["alpha.txt".into()]));
    workbench.set_terminal_focused(true);
    state.editor_options.scroll_lines = 1;
    mouse(
        &mut workbench,
        &state,
        &down,
        MouseKind::ScrollUp,
        "beta 08",
    );
    let up = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&up, "beta 08").1, hit(&down, "beta 08").1 + 1);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(alpha.3.path, "alpha.txt");

    state.editor_options.scroll_lines = 20;
    mouse(&mut workbench, &state, &up, MouseKind::ScrollUp, "beta 08");
    let blocked = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&blocked, "beta old").1, 1);
    publish_comparison_outcome(
        &mut workbench,
        &state,
        &alpha,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    let ready = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&ready, "beta old").1, 1);
    mouse(
        &mut workbench,
        &state,
        &ready,
        MouseKind::ScrollUp,
        "beta old",
    );
    let resumed = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&resumed, "beta old").1, 3);
}

#[test]
fn the_git_sidebar_receives_the_discard_decision_for_the_selected_file() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let mut registry = Registry::<()>::default();
    registry.scoped_buffer_command(
        "git.sidebar.discard",
        "Discard working changes in selected files",
        zess_plugin::CommandScope::focused(&["git-sidebar-unstaged"]),
        "git-sidebar",
        "discard",
    );
    registry.binding(
        "git-sidebar-unstaged",
        "normal",
        &["space", "g", "r"],
        "git.sidebar.discard",
    );
    workbench.set_catalog(registry.binding_catalog());
    let sidebar = workbench
        .git
        .as_ref()
        .unwrap()
        .pages
        .subscription()
        .unwrap();
    let purpose = "Restore working tree from index: \"alpha.txt\" · Enter confirm · Esc cancel";
    for (key, cancelled, token) in [("Esc", true, "client:1"), ("Enter", false, "client:2")] {
        for key in ["space", "g"] {
            workbench.key(key, &state, 100).unwrap();
        }
        let effects = workbench.key("r", &state, 100).unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Command(CommandAction::Invoke {
                target: CommandTarget::Page { subscription_id, .. }, name, ..
            }) if *subscription_id == sidebar && name == "git.sidebar.discard"
        )));
        let generation = sidebar_generation(&workbench);
        publish_git_update(
            &mut workbench,
            &state,
            sidebar,
            generation,
            ResourceUpdateKind::Page,
            vec![HostRequest::MiniBuffer {
                purpose: purpose.into(),
                text: String::new(),
                mode: zess_plugin::MiniBufferMode::Text,
                key_scope: None,
                confirmation: Some(token.into()),
            }],
            None,
        );
        assert!(workbench.key("x", &state, 100).unwrap().is_empty());
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(frame.prompt, purpose);
        if key == "Enter" {
            workbench.focus_git_sidebar(false);
        }
        let effects = workbench.key(key, &state, 100).unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Command(CommandAction::PagePrompt {
                subscription_id, input, purpose: submitted, confirmation: Some(answer), text, cancelled: result,
            }) if *subscription_id == sidebar && submitted == purpose && answer == token
                && text.is_empty() && *result == cancelled
                && input.selection.primary.as_deref() == Some("file:alpha.txt")
        )));
        workbench.page_prompt_result(sidebar, purpose, &zess_protocol::CommandOutcome::Applied);
        assert!(!workbench.editor.prompt_active());
    }
}

#[test]
fn the_command_prompt_can_stage_selected_files_without_a_key_binding() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let mut registry = Registry::<()>::default();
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
    registry.scoped_buffer_command(
        "git.sidebar.stage",
        "Stage selected files",
        zess_plugin::CommandScope::focused(&["git-sidebar-unstaged"]),
        "git-sidebar",
        "stage",
    );
    workbench.set_catalog(registry.binding_catalog());

    for key in ":git.sidebar.st".chars() {
        workbench.key(&key.to_string(), &state, 100).unwrap();
    }
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert!(
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains("Stage selected files"))
    );
    let effects = workbench.key("Enter", &state, 100).unwrap();
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Command(CommandAction::Invoke {
            target: CommandTarget::Page { input, .. },
            name,
            ..
        }) if name == "git.sidebar.stage" && input.selection.primary.as_deref() == Some("file:alpha.txt")
    )));
}

#[test]
fn changing_focus_during_a_git_prefix_consumes_the_next_key() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "command-prompt",
        "Open command prompt",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["a"], "command-prompt");
    registry.buffer_command(
        "git.sidebar.stage",
        "Stage selected files",
        "git-sidebar",
        "stage",
    );
    registry.binding(
        "git-sidebar-unstaged",
        "normal",
        &["space", "g", "a"],
        "git.sidebar.stage",
    );
    workbench.set_catalog(registry.binding_catalog());

    for key in ["space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    workbench.focus_git_sidebar(false);
    workbench.key("a", &state, 100).unwrap();
    assert!(!workbench.editor.prompt_active());
    workbench.key("a", &state, 100).unwrap();
    assert!(workbench.editor.prompt_active());
}

#[test]
fn remapped_git_operations_follow_the_effective_prefix() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let mut registry = Registry::<()>::default();
    registry.buffer_command(
        "git.sidebar.stage",
        "Stage selected files",
        "git-sidebar",
        "stage",
    );
    registry.binding(
        "git-sidebar-unstaged",
        "normal",
        &["space", "G", "s"],
        "git.sidebar.stage",
    );
    registry.register_action(
        "custom.action",
        "Custom action",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::External(()),
    );
    registry.binding("global", "normal", &["C-g", "x"], "custom.action");
    workbench.set_catalog(registry.binding_catalog());

    let has_label = |workbench: &mut Workbench, text: &str| {
        workbench
            .render(&state, 100, 12)
            .unwrap()
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains(text))
    };
    workbench.key("C-g", &state, 100).unwrap();
    assert!(has_label(&mut workbench, "Custom action"));
    assert!(!has_label(&mut workbench, "Git operations"));
    workbench.key("Esc", &state, 100).unwrap();

    for key in ["space", "G"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(has_label(&mut workbench, "Git operations"));
    assert!(has_label(&mut workbench, "Stage selected files"));
    let effects = workbench.key("s", &state, 100).unwrap();
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Command(CommandAction::Invoke {
            target: CommandTarget::Page { input, .. },
            name,
            ..
        }) if name == "git.sidebar.stage" && input.selection.primary.as_deref() == Some("file:alpha.txt")
    )));
}

#[test]
fn staging_disjoint_selections_keeps_the_gap_when_the_cursor_is_on_context() {
    use zess_protocol::{TextRange, workspace_view::DocumentViewState};

    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "before\nother\nold\ncontext\n",
        "a\nb\nc\ncontext\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "before");
    command(&mut workbench, &state, "focus-right");
    let pane = workbench.active_pane().unwrap();
    workbench
        .documents
        .restore_view(
            pane.buffer_id,
            pane.view_id,
            &DocumentViewState {
                ranges: vec![
                    TextRange { anchor: 0, head: 1 },
                    TextRange { anchor: 4, head: 7 },
                ],
                primary: 1,
                mode: "normal".into(),
                scroll: 0,
                horizontal_scroll: 0,
            },
        )
        .unwrap();
    for key in ["space", "g", "a"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, request, .. }]
            if request.lines == [0..=0, 2..=3]
    ));
}

#[test]
fn unified_selection_includes_deletions_between_current_lines_and_blocks_edits() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "shared\nold Ω\nend",
        "shared\nnew text\nend",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "old Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "shared");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "shared");
    for key in ["v", "j", "j", "l"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(workbench.git_selection_side(&state).is_none());
    for name in ["delete", "diff.apply-selection"] {
        let mut effects = Vec::new();
        assert!(
            workbench
                .native(name, Value::Null, &state, &mut effects)
                .is_err()
        );
        assert!(effects.is_empty());
        assert!(workbench.documents.requests().is_empty());
    }
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "shared\nold Ω\nne"
    )));
}

#[test]
fn counted_selection_between_deletions_includes_the_intervening_addition() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "old first\nshared\nold last",
        "new first\nshared\nnew last",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "old first");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "old first",
    );
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Release,
        "old first",
    );
    workbench.key("v", &state, 100).unwrap();
    command(&mut workbench, &state, "count-3");
    workbench.key("j", &state, 100).unwrap();
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "old first\nnew first\nshared\no"
    )));
}

#[test]
fn unified_source_selections_copy_intervening_deletions_once() {
    for (commands, expected) in [
        (
            &[
                "select-mode",
                "move-word-end-forward",
                "move-word-end-forward",
            ][..],
            "first\nremoved\nlast",
        ),
        (&["count-2", "select-lines"][..], "first\nremoved\nlast"),
        (&["select-mode", "page-half-down"][..], "first\nremoved\nl"),
    ] {
        let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(
            &mut workbench,
            &state,
            &read,
            7,
            "first\nremoved\nlast",
            "first\nlast",
        );
        let frame = project_frame_with_deletion(&mut workbench, &state, "removed");
        mouse(&mut workbench, &state, &frame, MouseKind::Press, "first");
        mouse(&mut workbench, &state, &frame, MouseKind::Release, "first");
        for name in commands {
            command(&mut workbench, &state, name);
        }
        let effects = command(&mut workbench, &state, "yank-to-clipboard");
        assert!(
            effects.iter().any(|effect| matches!(effect,
                Effect::ClipboardWrite { primary: false, text } if text == expected
            )),
            "{commands:?}"
        );
    }
}

#[test]
fn unified_horizontal_selection_crosses_the_line_ending_before_an_addition() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &read, 7, "old Ω\r\n", "new\r\n");
    let frame = project_frame_with_deletion(&mut workbench, &state, "old Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "new");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "new");
    for key in ["v", "h", "h"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "Ω\r\nn"
    )));
}

#[test]
fn dragging_from_an_addition_to_a_deletion_copies_both_in_display_order() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 7, "old Ω", "new text");
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "w text");
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "Ω");
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "Ω\nnew"
    )));
}

#[test]
fn keyboard_selection_yanks_across_project_files_to_the_chosen_register() {
    let (mut workbench, mut state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    state.styles = diff_styles();
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "before A\n",
        "alpha\tΩ\n",
    );
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &beta, 8, "original B", "beta live");
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "Ω");
    command(&mut workbench, &state, "goto-line-start");

    workbench.key("v", &state, 100).unwrap();
    command(&mut workbench, &state, "select-register");
    workbench.key("+", &state, 100).unwrap();
    for key in ["j", "l"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert_eq!(workbench.key_context(&state).mode, ModeId::SELECT);
    let frame = workbench.render(&state, 100, 12).unwrap();
    let (column, row) = hit(&frame, "Ω");
    assert_eq!(span_at(&frame, column, row).style, "selection");

    assert!(workbench.git_selection_side(&state).is_none());
    let mut effects = Vec::new();
    let result = workbench.native("diff.apply-selection", Value::Null, &state, &mut effects);
    assert!(result.is_err());
    assert!(effects.is_empty());
    assert!(workbench.documents.requests().is_empty());

    let effects = workbench.key("y", &state, 100).unwrap();
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "alpha\tΩ\nor"
    )));
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);
}

#[test]
fn dragging_backwards_across_project_files_copies_in_file_order_after_layout_switch() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &alpha, 7, "before A", "alpha Ω");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &beta, 8, "before B", "beta live");
    let frame = workbench.render(&state, 100, 12).unwrap();
    let (_, row) = hit(&frame, "beta live");
    let gutter = u16::try_from(document_column(&workbench, &frame))
        .expect("the editor area begins within the terminal width");
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::Press,
                column: gutter,
                row,
            },
            &state,
            frame.width,
            frame.height,
        )
        .unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "Ω");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "Ω");
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);

    mouse(&mut workbench, &state, &frame, MouseKind::Press, "ta live");
    for marker in ["live", "before A", "alpha Ω", "Ω"] {
        let frame = workbench.render(&state, 100, 12).unwrap();
        mouse(&mut workbench, &state, &frame, MouseKind::Drag, marker);
    }
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Release,
        "alpha Ω",
    );
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "beta live");
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert_eq!(workbench.key_context(&state).mode, ModeId::SELECT);

    command(&mut workbench, &state, "git-diff.toggle-layout");
    workbench.render(&state, 100, 12).unwrap();
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "Ω\nbefore B\nbet"
    )));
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
    let (column, row) = hit(frame, "+");
    assert_eq!(usize::from(column), document_column(workbench, frame));
    assert_eq!(span_at(frame, column, row).style, "linenr");
    let text: String = frame.rows[usize::from(row)]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert!(text.split_once('+').unwrap().1.trim().is_empty());
    row
}

#[test]
fn editing_a_project_diff_line_keeps_the_published_geometry_until_comparison_finishes() {
    use crate::workbench::git::CursorHunk;

    let (mut workbench, mut state) = show_folded_project_diff();
    state.editor_options.scroll_lines = 1;
    modal_diff_bindings(&mut workbench);
    let before = workbench.render(&state, 100, 12).unwrap();
    let fold = assert_fold_marker(&workbench, &before);
    let original = hit(&before, "old opening").1;
    let current = hit(&before, "new opening").1;
    assert!(matches!(
        workbench.git_cursor_hunk(&state),
        Some(CursorHunk::Exact(DiffSide::Unstaged))
    ));

    for key in ["i", "#", "Esc"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let waiting = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&waiting, "old opening").1, original);
    assert_eq!(hit(&waiting, "#new opening").1, current);
    assert_eq!(assert_fold_marker(&workbench, &waiting), fold);
    assert!(workbench.git_cursor_hunk(&state).is_none());

    mouse(
        &mut workbench,
        &state,
        &waiting,
        MouseKind::ScrollDown,
        "#new opening",
    );
    let scrolled = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&scrolled, "#new opening").1 + 1, current);
    mouse(
        &mut workbench,
        &state,
        &scrolled,
        MouseKind::ScrollUp,
        "#new opening",
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_git_comparison();
        if matches!(
            workbench.git_cursor_hunk(&state),
            Some(CursorHunk::Exact(DiffSide::Unstaged))
        ) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the edited comparison should finish"
        );
        std::thread::yield_now();
    }
    let updated = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&updated, "old opening").1, original);
    assert_eq!(hit(&updated, "#new opening").1, current);
    assert_eq!(assert_fold_marker(&workbench, &updated), fold);
}

#[test]
fn scrolling_down_uses_the_visible_diff_while_a_refresh_is_pending() {
    let (mut workbench, mut state) = show_folded_project_diff();
    state.editor_options.scroll_lines = 1;
    workbench.invalidate_git_sidebar_comparison(None);
    workbench.refresh_open_git_project(&state);
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(refresh.3.path, "review.txt");

    let before = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &before,
        MouseKind::ScrollDown,
        "old opening",
    );
    let after = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(
        hit(&after, "old opening").1 + 1,
        hit(&before, "old opening").1
    );
}

#[test]
fn inserting_a_line_above_the_project_diff_viewport_keeps_its_source_anchor() {
    let (mut workbench, mut state) = show_folded_project_diff();
    state.editor_options.scroll_lines = 6;
    let pane = workbench.active_pane().unwrap();
    let before = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &before,
        MouseKind::ScrollDown,
        "old opening",
    );
    let scrolled = workbench.render(&state, 100, 12).unwrap();
    let anchor = hit(&scrolled, "context 03").1;
    assert_eq!(anchor, 0);
    assert!(scrolled.cursor.is_none());

    workbench
        .documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.replace_line_range(pane.view_id, 1..2, "new line\ninserted line\n".into())
        })
        .unwrap();
    let waiting = workbench.render(&state, 100, 12).unwrap();
    assert!(waiting.cursor.is_none());
    assert_eq!(
        workbench
            .documents
            .position(pane.buffer_id, pane.view_id)
            .unwrap()
            .0,
        0
    );

    let updated = project_frame_with_deletion(&mut workbench, &state, "old closing");
    assert_eq!(hit(&updated, "context 03").1, anchor);
    assert!(updated.cursor.is_none());
    assert_fold_marker(&workbench, &updated);
}

#[test]
fn project_diff_opens_the_worktree_at_the_focused_baseline_line() {
    let (mut workbench, state) = show_folded_project_diff();
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "old opening",
    );
    let source = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "count-1");
    command(&mut workbench, &state, "count-7");
    command(&mut workbench, &state, "goto-file-start");
    let (baseline, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(
        baseline
            .view(crate::pages::live_diff::BASELINE_VIEW)
            .cursor()
            .0,
        16
    );

    assert!(workbench.key("g", &state, 100).unwrap().is_empty());
    let effects = workbench.key("space", &state, 100).unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::OpenComparisonSource { source: actual, path, line: 17 }]
            if *actual == source && path == "review.txt"
    ));
    assert!(workbench.active_git_project());
}

#[test]
fn counted_vertical_motions_cross_project_diff_folds_without_expanding_them() {
    let (mut workbench, state) = show_folded_project_diff();
    let previous = workbench.render(&state, 100, 12).unwrap();
    assert_fold_marker(&workbench, &previous);
    let pane = workbench.active_pane().unwrap();

    workbench.key("l", &state, 100).unwrap();
    command(&mut workbench, &state, "count-4");
    workbench.key("j", &state, 100).unwrap();
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((4, 1))
    );

    command(&mut workbench, &state, "count-2");
    workbench.key("j", &state, 100).unwrap();
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some((18, 1))
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_fold_marker(&workbench, &frame);

    workbench.key("v", &state, 100).unwrap();
    command(&mut workbench, &state, "count-2");
    workbench.key("Up", &state, 100).unwrap();
    let selections = workbench
        .documents
        .text(pane.buffer_id)
        .unwrap()
        .selections(pane.view_id);
    assert_eq!((selections[0].row, selections[0].column), (4, 1));
    assert_eq!(selections[0].anchor_row, 18);
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_fold_marker(&workbench, &frame);
}

#[test]
fn clicking_a_project_diff_fold_reveals_the_unchanged_source_lines() {
    let (mut workbench, state) = show_folded_project_diff();
    let folded = workbench.render(&state, 100, 12).unwrap();
    hit(&folded, "context 03");
    hit(&folded, "context 16");
    assert_fold_marker(&workbench, &folded);
    assert!(
        !folded
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains("context 04"))
    );

    workbench
        .command(
            zess_plugin::CommandInvocation {
                name: "git.diff.layout.toggle".into(),
                argument: None,
            },
            &state,
            &mut Vec::new(),
        )
        .unwrap();
    let split = workbench.render(&state, 100, 12).unwrap();
    let row = assert_fold_marker(&workbench, &split);
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::Press,
                column: split.width - 1,
                row,
            },
            &state,
            split.width,
            split.height,
        )
        .unwrap();
    let split = workbench.render(&state, 100, 12).unwrap();
    mouse(&mut workbench, &state, &split, MouseKind::Press, "+");
    let expanded = workbench.render(&state, 100, 12).unwrap();
    hit(&expanded, "context 04");
    let (column, _) = hit(&expanded, "context 05");
    let split_column = hit(&expanded, "new opening").0;
    assert!(column < split_column);
    assert!(
        !expanded
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text == "+" && span.style == "linenr")
    );

    mouse(
        &mut workbench,
        &state,
        &expanded,
        MouseKind::Press,
        "context 05",
    );
    let (baseline, _) = workbench.active_git_baseline().unwrap();
    assert!(baseline.readonly());
    assert_eq!(
        baseline.selections(crate::pages::live_diff::BASELINE_VIEW)[0].row,
        5
    );
}

#[test]
fn a_project_diff_fold_remains_clickable_when_the_gutter_has_no_line_numbers() {
    let (mut workbench, state) = show_folded_project_diff();
    let narrow = workbench.render(&state, 4, 12).unwrap();
    assert_fold_marker(&workbench, &narrow);
    mouse(&mut workbench, &state, &narrow, MouseKind::Press, "+");

    let expanded = workbench.render(&state, 100, 12).unwrap();
    hit(&expanded, "context 04");
}

#[test]
fn project_diff_fold_keys_act_on_the_focused_fold_and_preserve_its_source_position() {
    let (mut workbench, state) = open_project_diff_for(&["review.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let first = numbered_lines("first", 1..=18);
    let second = numbered_lines("second", 1..=18);
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        &format!("old opening\n{first}old middle\n{second}old closing"),
        &format!("new opening\n{first}new middle\n{second}new closing"),
    );
    project_frame_with_deletion(&mut workbench, &state, "old opening");
    command(&mut workbench, &state, "focus-right");
    let pane = workbench.active_pane().unwrap();

    for key in ["z", "j", "z", "j"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let frame = workbench.render(&state, 100, 48).unwrap();
    assert_eq!(frame.cursor.unwrap().1, hit(&frame, "second 03").1 + 1);
    for key in ["z", "o", "j", "l"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let expanded = workbench.render(&state, 100, 48).unwrap();
    hit(&expanded, "second 04");
    assert_eq!(
        assert_fold_marker(&workbench, &expanded),
        hit(&expanded, "first 03").1 + 1
    );
    let source_position = workbench.documents.position(pane.buffer_id, pane.view_id);

    for key in ["z", "c"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let closed = workbench.render(&state, 100, 48).unwrap();
    assert_eq!(closed.cursor.unwrap().1, hit(&closed, "second 03").1 + 1);
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        source_position
    );
    for key in ["z", "a", "z", "k", "z", "a"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let opened = workbench.render(&state, 100, 48).unwrap();
    hit(&opened, "first 04");
    hit(&opened, "second 04");
}

#[test]
fn project_diff_fold_all_keys_apply_to_files_loaded_after_the_command() {
    let (mut workbench, state) = open_project_diff_for(&["first.txt", "second.txt", "third.txt"]);
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    let context = numbered_lines("context", 1..=18);
    publish_project_file(
        &mut workbench,
        &state,
        &first,
        7,
        &format!("first old\n{context}first old end"),
        &format!("first new\n{context}first new end"),
    );
    project_frame_with_deletion(&mut workbench, &state, "first old");
    workbench.render(&state, 100, 48).unwrap();
    let [second, third] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(second.3.path, "second.txt");
    command(&mut workbench, &state, "focus-right");
    for key in ["z", "R"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let later = numbered_lines("later", 1..=18);
    publish_project_file(
        &mut workbench,
        &state,
        &second,
        8,
        &format!("second old\n{later}second old end"),
        &format!("second new\n{later}second new end"),
    );
    let opened = project_frame_with_deletion_at_height(&mut workbench, &state, "second old", 60);
    hit(&opened, "context 04");
    hit(&opened, "later 04");

    for key in ["z", "M"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(comparison_reads(&workbench).is_empty());
    assert_eq!(third.3.path, "third.txt");
    publish_project_file(
        &mut workbench,
        &state,
        &third,
        9,
        &format!("third old\n{context}third old end"),
        &format!("third new\n{context}third new end"),
    );
    let closed = project_frame_with_deletion_at_height(&mut workbench, &state, "third old", 48);
    assert_eq!(
        closed
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .filter(|span| span.text == "+" && span.style == "linenr")
            .count(),
        3,
    );
}

#[test]
fn filtering_the_git_sidebar_keeps_the_active_project_diff_file_without_requests() {
    let mut registry = Registry::<()>::default();
    registry.mode("git-sidebar", "filter");
    registry.register_action(
        "data.filter",
        "Filter items",
        zess_plugin::CommandScope::focused(&["filter-list"]),
        CommandImplementation::Native,
    );
    registry.binding("filter-list", "normal", &["/"], "data.filter");
    registry.register_action(
        "prompt.cancel",
        "Cancel prompt",
        zess_plugin::CommandScope::focused(&["global"]),
        CommandImplementation::Native,
    );
    registry.binding("global", "prompt", &["Esc"], "prompt.cancel");
    registry.register_action(
        "prompt.submit",
        "Submit prompt",
        zess_plugin::CommandScope::focused(&["global"]),
        CommandImplementation::Native,
    );
    registry.binding("global", "prompt", &["Enter"], "prompt.submit");
    let (mut workbench, state) = browser();
    let wire = serde_json::to_value(registry.binding_catalog()).unwrap();
    workbench.set_catalog(serde_json::from_value(wire).unwrap());
    let (sidebar, generation) = open_git_sidebar(&mut workbench, &state);
    let files = [
        "aaa/alpha.txt",
        "client/src/beta.txt",
        "other/client/src/beta.txt",
    ];
    publish_sidebar(
        &mut workbench,
        &state,
        sidebar,
        generation,
        DiffSide::Unstaged,
        &files,
    );
    let [initial] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(initial.3.path, "aaa/alpha.txt");

    workbench.render(&state, 100, 18).unwrap();
    workbench.pages.take_requests();
    workbench.key("/", &state, 100).unwrap();
    workbench.paste("./client/src", &state).unwrap();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:client/src/beta.txt")
    );
    assert!(workbench.pages.take_requests().is_empty());
    workbench.key("Esc", &state, 100).unwrap();
    assert!(!workbench.editor.prompt_active());
    let saved = workbench.git.as_ref().unwrap().pages.snapshot();
    assert_eq!(saved.stack.last().unwrap().mode, "normal");
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:aaa/alpha.txt")
    );
    assert!(workbench.pages.take_requests().is_empty());

    workbench.key("/", &state, 100).unwrap();
    workbench.paste("./client/src", &state).unwrap();
    workbench.key("Enter", &state, 100).unwrap();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:client/src/beta.txt")
    );
    assert!(workbench.pages.take_requests().is_empty());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The publications build on the preceding worktree revisions so the test can distinguish applicable deltas from a gap that requires a snapshot."
)]
fn git_deltas_preserve_remote_paths_and_request_a_snapshot_only_after_a_gap() {
    use zess_git::{GitLineCountPhase, GitWorktreeUpdate, LineStats};

    let (mut workbench, state) = browser();
    let (sidebar, sidebar_generation) = open_git_sidebar(&mut workbench, &state);
    let mut untracked = git_worktree_snapshot(
        &state,
        &["new.txt", "other.txt"],
        &[],
        &["new.txt", "other.txt"],
    );
    untracked.entries[0].status = zess_git::WorktreeEntryStatus::Untracked;
    untracked.line_counts = GitLineCountPhase::Pending;
    let publish = |workbench: &mut Workbench, subscription_id, generation, snapshot| {
        let metadata = git_file_metadata(workbench, subscription_id);
        workbench
            .apply_resource(
                ResourceUpdate {
                    subscription_id,
                    generation,
                    kind: ResourceUpdateKind::Page,
                    document_scoped: false,
                    cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                    metadata: Some(metadata),
                    patch_revision: None,
                    document: None,
                    output: PluginOutput {
                        display: Some(Display::default()),
                        git_worktree: Some(snapshot),
                        ..Default::default()
                    },
                },
                &state,
            )
            .unwrap();
    };
    publish(
        &mut workbench,
        sidebar,
        sidebar_generation,
        GitWorktreeUpdate::Snapshot(untracked.clone()),
    );

    let mut added = git_worktree_snapshot(
        &state,
        &["new.txt", "other.txt"],
        &["new.txt"],
        &["other.txt"],
    );
    added.entries[0].status = zess_git::WorktreeEntryStatus::Tracked {
        index: zess_git::TrackedChange::Added,
        worktree: zess_git::TrackedChange::Unmodified,
    };
    added.line_counts = GitLineCountPhase::Pending;
    let changes = workbench.pages.subscription().unwrap();
    let stage_delta = added.delta_from(&untracked).unwrap();
    assert_eq!(stage_delta.upserted.len(), 1);
    publish(
        &mut workbench,
        changes,
        0,
        GitWorktreeUpdate::Delta(stage_delta.clone()),
    );
    publish(
        &mut workbench,
        sidebar,
        sidebar_generation,
        GitWorktreeUpdate::Delta(stage_delta),
    );

    let mut old_counts = untracked.clone();
    old_counts.line_counts = GitLineCountPhase::Complete;
    old_counts.entries[0].line_stats = Some(LineStats {
        additions: 99,
        deletions: 0,
    });
    publish(
        &mut workbench,
        sidebar,
        sidebar_generation,
        GitWorktreeUpdate::Delta(old_counts.delta_from(&untracked).unwrap()),
    );
    let git = workbench.git.as_ref().unwrap();
    assert!(
        git.pages
            .git_sidebar_selection_has_changes(DiffSide::Staged)
    );
    assert!(
        !git.pages
            .git_sidebar_selection_has_changes(DiffSide::Unstaged)
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    let (_, row) = hit(&frame, "new.txt");
    assert!(
        frame.rows[usize::from(row)]
            .spans
            .iter()
            .any(|span| span.text == "A")
    );
    assert!(
        !frame.rows[usize::from(row)]
            .spans
            .iter()
            .any(|span| span.text == "+99")
    );
    hit(&frame, "other.txt");
    let recoveries = |workbench: &Workbench| {
        workbench
            .pages
            .take_requests()
            .into_iter()
            .filter_map(|message| match message {
                ClientMessage::Resource {
                    request: ResourceRequest::GitWorktree { subscription_id },
                } => Some(subscription_id),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(recoveries(&workbench).is_empty());

    let mut counted = added.clone();
    counted.line_counts = GitLineCountPhase::Complete;
    counted.entries[0].line_stats = Some(LineStats {
        additions: 7,
        deletions: 0,
    });
    publish(
        &mut workbench,
        changes,
        0,
        GitWorktreeUpdate::Delta(counted.delta_from(&added).unwrap()),
    );

    comparison_reads(&workbench);
    let mut same_status = counted.clone();
    same_status.scan = zess_git::GitStatusRevision::next();
    let mut rewritten = same_status.delta_from(&counted).unwrap();
    assert!(rewritten.upserted.is_empty());
    rewritten.changed_comparisons.push("new.txt".into());
    publish(
        &mut workbench,
        changes,
        0,
        GitWorktreeUpdate::Delta(rewritten.clone()),
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(read.3.path, "new.txt");
    publish(
        &mut workbench,
        sidebar,
        sidebar_generation,
        GitWorktreeUpdate::Delta(rewritten),
    );
    assert!(comparison_reads(&workbench).is_empty());

    let predecessor = git_worktree_snapshot(&state, &["other.txt"], &[], &["other.txt"]);
    let latest = git_worktree_snapshot(&state, &["other.txt"], &["other.txt"], &[]);
    let gap = latest.delta_from(&predecessor).unwrap();
    for _ in 0..2 {
        publish(
            &mut workbench,
            sidebar,
            sidebar_generation,
            GitWorktreeUpdate::Delta(gap.clone()),
        );
    }
    assert_eq!(recoveries(&workbench), [sidebar]);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:new.txt")
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "new.txt");
    publish(
        &mut workbench,
        sidebar,
        sidebar_generation,
        GitWorktreeUpdate::Snapshot(latest),
    );
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:other.txt")
    );
    assert!(recoveries(&workbench).is_empty());
}

fn open_two_file_project_diff() -> (Workbench, SessionSnapshot) {
    let state = SessionSnapshot {
        buffers: vec![zess_protocol::BufferSummary {
            id: 8,
            kind: BufferKind::Text { path: None },
            modified: false,
            definition_supported: false,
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

#[test]
fn writing_and_quitting_a_file_layer_returns_to_the_focused_git_sidebar_after_the_save() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    let previous = workbench.active_pane();
    assert!(workbench.git_sidebar_focused());
    let path = ".git/COMMIT_EDITMSG";
    state.buffers.push(zess_protocol::BufferSummary {
        id: 9,
        kind: BufferKind::Text {
            path: Some(path.into()),
        },
        modified: false,
        definition_supported: false,
        diagnostics: None,
    });
    assert!(workbench.open_file_layer(9, &state));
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
            &state,
        )
        .unwrap();
    hit(
        &workbench.render(&state, 100, 12).unwrap(),
        "Commit subject",
    );
    assert!(!workbench.git_sidebar_focused());

    for action in ["write", "write-quit"] {
        assert!(command(&mut workbench, &state, action).is_empty());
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
                &state,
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
    assert!(workbench.git_sidebar_focused());
    assert_eq!(workbench.active_pane(), previous);
    hit(&workbench.render(&state, 100, 12).unwrap(), "alpha live");
}

#[test]
fn window_focus_moves_through_both_diff_sides_between_the_sidebar_and_a_split() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git-diff.toggle-layout");
    command(&mut workbench, &state, "focus-right");
    command(&mut workbench, &state, "move-down");
    let project = workbench.active_pane().unwrap();
    assert_eq!(project.buffer_id, 8);
    command(&mut workbench, &state, "vsplit");
    let split = workbench.active_pane().unwrap();
    assert_ne!(project.view_id, split.view_id);
    workbench.render(&state, 160, 16).unwrap();
    assert!(workbench.active_git_project());
    assert_eq!(workbench.documents.position(8, split.view_id), Some((1, 0)));
    command(&mut workbench, &state, "focus-left");
    assert!(workbench.active_git_baseline().is_some());
    command(&mut workbench, &state, "focus-left");
    assert_eq!(workbench.active_pane(), Some(project));
    assert!(workbench.active_git_project());
    assert!(workbench.active_git_baseline().is_none());
    command(&mut workbench, &state, "focus-left");
    assert!(workbench.active_git_baseline().is_some());
    command(&mut workbench, &state, "focus-left");
    assert!(workbench.git_sidebar_focused());

    command(&mut workbench, &state, "focus-right");
    assert!(workbench.active_git_baseline().is_some());
    command(&mut workbench, &state, "focus-right");
    assert_eq!(workbench.active_document(&state), Some(project));
    assert!(workbench.active_git_baseline().is_none());
    assert_eq!(
        workbench.documents.position(8, project.view_id),
        Some((1, 0))
    );
    command(&mut workbench, &state, "focus-right");
    assert_eq!(workbench.active_pane(), Some(split));

    command(&mut workbench, &state, "git.sidebar-focus");
    command(&mut workbench, &state, "focus-right");
    assert_eq!(workbench.active_document(&state), Some(project));
    assert_eq!(
        workbench.documents.position(8, project.view_id),
        Some((1, 0))
    );
}

#[test]
fn moving_left_from_a_unified_diff_without_deletions_focuses_the_sidebar() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "context\n",
        "added\ncontext\n",
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !workbench.poll_git_comparison() {
        assert!(
            std::time::Instant::now() < deadline,
            "Git comparison did not finish"
        );
        std::thread::yield_now();
    }
    command(&mut workbench, &state, "focus-right");
    let frame = workbench.render(&state, 100, 12).unwrap();
    hit(&frame, "added");
    assert!(workbench.active_git_project());
    command(&mut workbench, &state, "focus-left");
    assert!(workbench.git_sidebar_focused());
}

#[test]
fn the_git_sidebar_toggle_remains_available_alongside_project_layout_keys() {
    let (mut workbench, state) = open_two_file_project_diff();
    let mut registry = Registry::<()>::default();
    project_diff_bindings(&mut registry);
    registry.register_action(
        "git.sidebar",
        "Toggle Git sidebar",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["space", "g", "g"], "git.sidebar");
    workbench.set_catalog(registry.binding_catalog());
    command(&mut workbench, &state, "focus-right");
    assert!(workbench.active_git_project());
    for key in ["space", "g", "s"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let split = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&split, "alpha base").1, hit(&split, "alpha live").1);
    for key in ["space", "g", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
    assert!(workbench.active_git_project());
}

fn assert_inline_diff(frame: &Frame, prefix: &str, word: &str, role: &str) {
    let (column, row) = hit(frame, &format!("{prefix}{word}"));
    let word_start = column + u16::try_from(prefix.width()).expect("the prefix fits in the frame");
    let marker = assert_diff_gutter(frame, column, row, role);
    let terminal = crate::TerminalRow::new(Some(&frame.rows[usize::from(row)]), &frame.styles);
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

#[test]
fn project_diff_aligns_reindented_lines_without_changing_the_staged_range() {
    let (mut workbench, state) = open_project_diff_for(&["example.rs"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "let (removed, id) =\n    if ready {\n        read(id);\n    };\n",
        "let (id) = if ready {\n    read(id);\n};\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "let (removed, id)");
    let (x, y) = hit(&frame, "removed");
    assert_eq!(span_at(&frame, x, y).style, "diff.deleted.word");
    let (x, y) = hit(&frame, "if ready");
    assert_eq!(span_at(&frame, x, y).style, "diff.deleted");
    let (x, y) = hit(&frame, "read(id)");
    assert_eq!(y, hit(&frame, "let (id)").1 + 1);
    assert_eq!(hit(&frame, "←").1, y);
    assert!(!span_at(&frame, x, y).style.starts_with("diff."));
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "read(id)");
    let pane = workbench.active_pane().unwrap();
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((1, 4)));
    command(&mut workbench, &state, "git-diff.toggle-layout");
    let split = workbench.render(&state, 120, 12).unwrap();
    let (_, row) = hit(&split, "read(id)");
    let text: String = split.rows[usize::from(row)]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert_eq!(text.matches("read(id)").count(), 2);
    mouse(&mut workbench, &state, &split, MouseKind::Press, "read(id)");
    workbench.key("g", &state, 120).unwrap();
    let effects = workbench.key("space", &state, 120).unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::OpenComparisonSource { line: 1, .. }]
    ));
    command(&mut workbench, &state, "focus-right");
    command(&mut workbench, &state, "git-diff.stage-hunk");
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id: 7,
            request,
            ..
        },
    ] = requests.as_slice()
    else {
        panic!("expected a stage request for the reindented hunk")
    };
    assert_eq!(request.lines.len(), 1);
    assert_eq!(request.lines[0], 0..=2);
}

#[test]
fn project_diff_matches_return_values_across_a_blank_line() {
    let (mut workbench, state) = open_project_diff_for(&["example.rs"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "let snapshot = load();\n\n(snapshot, Some(id),\n Some(history))\n",
        "(Some(id), Some(history))\n\nlet snapshot = load_all();\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "let snapshot = load();");
    let (x, y) = hit(&frame, "(Some(id), Some(history))");
    assert_eq!(span_at(&frame, x + 1, y).style, "diff.added");
    let (x, y) = hit(&frame, "snapshot, Some(id)");
    assert_eq!(span_at(&frame, x, y).style, "diff.deleted.word");
}

#[test]
fn project_diff_keeps_both_sides_of_an_indentation_only_change_accessible() {
    let (mut workbench, state) = open_project_diff_for(&["example.rs"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "\tread(id);\n",
        "  read(id);\n",
    );
    command(&mut workbench, &state, "git-diff.toggle-layout");
    let split = project_frame_with_deletion(&mut workbench, &state, "read(id)");
    let (old, _) = hit(&split, "read(id)");
    command(&mut workbench, &state, "git-diff.toggle-layout");
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    let frame = workbench.render(&state, 100, 12).unwrap();
    let (current, row) = hit(&frame, "read(id)");
    assert_eq!(hit(&frame, "←").1, row);
    assert_eq!(current + 2, old);
    command(&mut workbench, &state, "focus-left");
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&frame, "read(id)"), (old, row));
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "read(id)");
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "d(id)");
    mouse(&mut workbench, &state, &frame, MouseKind::Release, "d(id)");
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "read"
    )));
}

#[test]
fn project_diff_highlights_only_inserted_words_on_a_replaced_line() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "column: Ident,\n",
        "column: &'a Ident,\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "column: Ident,");
    assert_solid_diff_line(&frame, "column: Ident,", frame.width, "diff.deleted");
    let (x, y) = hit(&frame, "&'a");
    let word = span_at(&frame, x, y);
    assert_eq!(word.text, "&'a");
    assert_eq!(word.style, "diff.added.word");
    for column in [x - 1, x + 3, x + 4, frame.width - 1] {
        assert_eq!(span_at(&frame, column, y).style, "diff.added");
    }
}

#[test]
fn project_diff_keeps_deleted_function_lines_uniform_after_a_rewritten_header() {
    let (mut workbench, mut state) = open_project_diff_for(&["example.rs"]);
    state.styles = diff_styles();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "impl<'a> ScalarField<'a> {\n    fn get(&'a self) -> &'a Ident {\n        &self.column\n    }\n\n",
        "impl ScalarField<'_> {\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "impl<'a>");
    let (x, y) = hit(&frame, "impl<'a>");
    assert_eq!(span_at(&frame, x + 4, y).style, "diff.deleted.word");
    let (x, y) = hit(&frame, "'_>");
    assert_eq!(span_at(&frame, x + 1, y).style, "diff.added.word");
    let (x, y) = hit(&frame, "    fn get");
    for row in y..y + 4 {
        for column in x..frame.width {
            assert_eq!(span_at(&frame, column, row).style, "diff.deleted");
        }
    }
}

#[test]
fn project_diff_highlights_words_after_a_tab_and_a_wide_character() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "\t界 old end\n",
        "\t界 new end\n",
    );
    let frame = project_frame_with_deletion(&mut workbench, &state, "界 old end");
    for (word, role) in [("old", "diff.deleted.word"), ("new", "diff.added.word")] {
        let (x, y) = hit(&frame, word);
        let span = span_at(&frame, x, y);
        assert_eq!(span.text, word);
        assert_eq!(span.style, role);
        assert_ne!(span_at(&frame, x - 1, y).style, role);
        assert_ne!(span_at(&frame, x + 3, y).style, role);
    }
}

#[test]
fn reopening_git_reveals_the_diff_under_the_stack_manager() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git.sidebar");
    let pane = workbench.active_pane().unwrap();
    let diff = workbench.stack_top(pane.view_id).unwrap();
    command(&mut workbench, &state, "stack.open-manager");
    assert!(!workbench.git_project_visible());

    command(&mut workbench, &state, "git.sidebar");
    assert!(workbench.git_sidebar_focused());
    assert_eq!(workbench.stack_top(pane.view_id), Some(diff));
    assert_eq!(project_pane(&workbench), pane);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn reopening_a_covered_sidebar_keeps_its_target() {
    let (mut workbench, state) = open_two_file_project_diff();
    let view = workbench.active_pane().unwrap().view_id;
    let sidebar = workbench.stack_top(view).unwrap();
    let diff = project_pane(&workbench);
    command(&mut workbench, &state, "stack.open-manager");
    command(&mut workbench, &state, "git.sidebar");
    assert!(workbench.git_sidebar_focused());
    assert_eq!(workbench.stack_top(view), Some(sidebar));
    command(&mut workbench, &state, "data.move-down");
    assert_eq!(
        project_pane(&workbench),
        DocumentPane {
            buffer_id: 8,
            ..diff
        }
    );
}

#[test]
fn a_pending_comparison_survives_closing_the_diff_that_requested_it() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    command(&mut workbench, &state, "git-sidebar.open");
    let original = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "vsplit");
    let copy = workbench.active_pane().unwrap();
    workbench.render(&state, 140, 14).unwrap();
    workbench.focus_pane(original.view_id);
    command(&mut workbench, &state, "quit");
    workbench.focus_pane(copy.view_id);
    assert!(comparison_reads(&workbench).is_empty());

    show_project_file(&mut workbench, &state, &read, 8, "old", "live");
    assert_eq!(
        workbench.active_document(&state),
        Some(DocumentPane {
            buffer_id: 8,
            ..copy
        })
    );
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn a_split_diff_copies_the_baseline_cursor_and_moves_independently() {
    let (mut workbench, state) = show_folded_project_diff();
    let original = workbench.active_pane().unwrap();
    workbench.key("h", &state, 100).unwrap();
    command(&mut workbench, &state, "vsplit");
    let baseline = |workbench: &Workbench| {
        workbench
            .active_git_baseline()
            .map(|(text, _)| text.view(BASELINE_VIEW).cursor())
    };
    assert_eq!(baseline(&workbench), Some((0, "old opening".len())));
    workbench.key("l", &state, 100).unwrap();
    assert_eq!(baseline(&workbench), None);
    workbench.focus_pane(original.view_id);
    assert_eq!(baseline(&workbench), Some((0, "old opening".len())));
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn a_split_diff_keeps_the_cross_file_selection_when_the_original_clears_it() {
    let (mut workbench, state) = open_two_file_project_diff();
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "alpha live",
    );
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, "beta live");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Release,
        "beta live",
    );
    let original = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "vsplit");
    let copy = workbench.active_pane().unwrap();
    workbench.focus_pane(original.view_id);
    command(&mut workbench, &state, "escape");
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);
    workbench.focus_pane(copy.view_id);
    assert_eq!(workbench.key_context(&state).mode, ModeId::SELECT);
    let effects = command(&mut workbench, &state, "yank-to-clipboard");
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::ClipboardWrite { primary: false, text } if text == "alpha live\nbeta base\nb"
    )));
}

#[test]
fn a_pasted_project_diff_keeps_its_own_file_while_the_sidebar_navigates_the_original() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    let original = workbench.active_pane().unwrap();
    for action in [
        "stack.open-manager",
        "data.move-down",
        "yank",
        "data.goto-first",
        "paste-before",
        "stack.split-right",
    ] {
        command(&mut workbench, &state, action);
    }
    let copy = workbench.active_pane().unwrap();
    assert_ne!(copy.view_id, original.view_id);
    assert!(workbench.active_git_project());
    command(&mut workbench, &state, "git.sidebar-focus");
    command(&mut workbench, &state, "data.move-down");
    assert!(workbench.git_sidebar_focused());
    let frame = workbench.render(&state, 160, 16).unwrap();
    hit(&frame, "alpha live");
    hit(&frame, "beta live");
    workbench.focus_pane(original.view_id);
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 8);
    workbench.focus_pane(copy.view_id);
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 7);
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn escape_leaves_selection_mode_before_closing_only_the_focused_sidebar() {
    let (mut workbench, state) = open_project_diff_for(&["alpha", "beta"]);
    let original = workbench.active_pane().unwrap().view_id;
    let subscription = workbench.git.as_ref().unwrap().pages.subscription();
    command(&mut workbench, &state, "hsplit");
    let copy = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "data.select-mode");
    workbench.focus_pane(original);
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);
    workbench.focus_pane(copy);
    assert_eq!(workbench.key_context(&state).mode, ModeId::SELECT);

    command(&mut workbench, &state, "data.escape");
    assert!(workbench.git_sidebar_pane(copy));
    assert_eq!(workbench.key_context(&state).mode, ModeId::NORMAL);
    command(&mut workbench, &state, "data.escape");
    assert!(!workbench.git_sidebar_pane(copy));
    assert!(workbench.git_sidebar_pane(original));
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.subscription(),
        subscription
    );
}

#[test]
fn scrolling_an_inactive_sidebar_only_moves_that_list_and_keeps_one_subscription_size() {
    let (mut workbench, mut state) = open_project_diff_for(&[
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
    ]);
    state.editor_options.scroll_lines = 2;
    let original = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "hsplit");
    let copy = workbench.active_pane().unwrap().view_id;
    let width = 100;
    let height = 20;
    workbench.render(&state, width, height).unwrap();
    workbench.pages.take_requests();
    workbench.render(&state, width, height).unwrap();
    assert!(
        !workbench
            .pages
            .take_requests()
            .iter()
            .any(|message| matches!(
                message,
                ClientMessage::Resource {
                    request: ResourceRequest::Update {
                        event: ResourceEvent::Resize,
                        ..
                    }
                }
            ))
    );

    let panes = workbench.pane_rectangles(width, height);
    let area = |id| panes.iter().find(|(pane, _)| pane.view_id == id).unwrap().1;
    let target = area(original);
    assert_ne!(target.height, area(copy).height);
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::ScrollDown,
                column: u16::try_from(target.x).unwrap(),
                row: u16::try_from(target.y).unwrap(),
            },
            &state,
            width,
            height,
        )
        .unwrap();
    assert_eq!(workbench.active_pane().unwrap().view_id, copy);
    let scroll = |workbench: &Workbench| {
        workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .git_sidebar_position()
            .unwrap()
            .scroll
    };
    assert_eq!(scroll(&workbench), 0);
    workbench.focus_pane(original);
    assert_eq!(scroll(&workbench), 2);
}

#[test]
fn returning_from_a_project_diff_reveals_the_document_and_detaches_the_sidebar() {
    let (mut workbench, state) = open_two_file_project_diff();
    let sidebar = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git-sidebar.open");
    let pane = workbench.active_pane().unwrap();
    let layer = workbench.stack_top(pane.view_id).unwrap();
    command(&mut workbench, &state, "preview.return");
    assert_eq!(workbench.stack_layer_view(layer), None);
    assert_eq!(
        workbench.active_pane(),
        Some(DocumentPane {
            buffer_id: 7,
            ..pane
        })
    );
    workbench.focus_pane(sidebar);
    command(&mut workbench, &state, "git-sidebar.open");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(read.3.path, "beta.txt");
    assert_ne!(workbench.active_pane().unwrap().view_id, pane.view_id);
}

#[test]
fn a_split_sidebar_opens_its_own_diff_without_moving_the_original_selection() {
    let (mut workbench, state) = open_two_file_project_diff();
    let sidebar = workbench.active_pane().unwrap().view_id;
    let original = project_pane(&workbench);
    command(&mut workbench, &state, "hsplit");
    let copy = workbench.active_pane().unwrap().view_id;
    assert_ne!(copy, sidebar);
    assert!(workbench.git_sidebar_focused());
    command(&mut workbench, &state, "data.move-down");
    assert!(workbench.git_sidebar_focused());
    command(&mut workbench, &state, "git-sidebar.open");
    let opened = workbench.active_document(&state).unwrap();
    assert_ne!(opened.view_id, original.view_id);
    assert_eq!(opened.buffer_id, 8);
    workbench.focus_pane(sidebar);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    command(&mut workbench, &state, "git-sidebar.open");
    assert_eq!(workbench.active_document(&state), Some(original));
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn scrolling_an_inactive_diff_updates_its_sidebar_without_moving_focus() {
    let (mut workbench, state) = open_two_file_project_diff();
    let sidebar = workbench.active_pane().unwrap().view_id;
    let original = project_pane(&workbench);
    command(&mut workbench, &state, "hsplit");
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git-sidebar.open");
    let focused = workbench.active_pane().unwrap();

    let frame = workbench.render(&state, 160, 16).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha live",
    );
    assert_eq!(workbench.active_pane(), Some(focused));

    workbench.focus_pane(sidebar);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
    command(&mut workbench, &state, "git-sidebar.open");
    assert_eq!(
        workbench.active_document(&state),
        Some(DocumentPane {
            buffer_id: 8,
            view_id: original.view_id,
        })
    );
}

#[test]
fn a_document_visit_does_not_replace_the_diff_cursor_in_the_same_file() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    command(&mut workbench, &state, "move-down");
    let pane = workbench.active_document(&state).unwrap();
    assert_eq!(workbench.documents.position(8, pane.view_id), Some((1, 0)));
    workbench.document_opened(pane.view_id, 8, &state);
    assert!(!workbench.active_git_project());
    command(&mut workbench, &state, "goto-file-start");
    assert_eq!(workbench.documents.position(8, pane.view_id), Some((0, 0)));
    command(&mut workbench, &state, "insert");
    workbench.paste("header\n", &state).unwrap();
    command(&mut workbench, &state, "escape");
    command(&mut workbench, &state, "quit");
    assert!(workbench.active_git_project());
    assert_eq!(workbench.documents.position(8, pane.view_id), Some((2, 0)));
}

fn restore_two_file_project(workbench: &Workbench, state: &mut SessionSnapshot) -> Workbench {
    state.buffers.push(zess_protocol::BufferSummary {
        id: 7,
        kind: BufferKind::Text { path: None },
        modified: false,
        definition_supported: false,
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
        &["alpha.txt", "beta.txt"],
    );
    restored
}

#[test]
fn restoring_a_project_preserves_the_visible_file_in_each_diff() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    let original = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "vsplit");
    let copy = workbench.active_pane().unwrap();
    command(&mut workbench, &state, "git.sidebar-focus");
    command(&mut workbench, &state, "data.move-down");
    command(&mut workbench, &state, "git-sidebar.open");
    assert_eq!(workbench.active_pane().unwrap().view_id, original.view_id);

    let mut restored = restore_two_file_project(&workbench, &mut state);
    let [beta, alpha] = comparison_reads(&restored).try_into().unwrap();
    assert_eq!((&*beta.3.path, &*alpha.3.path), ("beta.txt", "alpha.txt"));
    publish_project_file(&mut restored, &state, &beta, 8, "base", "beta");
    publish_project_file(&mut restored, &state, &alpha, 7, "old", "alpha");
    restored.render(&state, 160, 16).unwrap();
    assert_eq!(restored.active_document(&state).unwrap().buffer_id, 8);
    restored.focus_pane(copy.view_id);
    assert_eq!(restored.active_document(&state).unwrap().buffer_id, 7);
}

#[test]
fn a_diff_keeps_its_unsaved_worktree_while_waiting_for_the_first_snapshot() {
    let (mut workbench, mut state) = open_project_diff_for(&["beta.txt"]);
    state.buffers.push(zess_protocol::BufferSummary {
        id: 8,
        kind: BufferKind::Text { path: None },
        modified: true,
        definition_supported: false,
        diagnostics: None,
    });
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        8,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot(&read.3.path, &"a".repeat(40), "base\n"),
        },
    );
    assert!(workbench.stack_documents().contains(&8));
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    assert!(
        workbench
            .native("write-quit", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    assert!(workbench.active_git_project());
}

#[test]
fn saving_a_restored_diff_includes_dirty_files_outside_the_prefetch_window() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    state.buffers[0].modified = true;
    let mut restored = restore_two_file_project(&workbench, &mut state);
    let [alpha] = comparison_reads(&restored).try_into().unwrap();
    publish_project_file(&mut restored, &state, &alpha, 7, "old", "alpha");
    restored
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 8,
                version: 2,
                modified: true,
                readonly: false,
                language: None,
                path: None,
                text: "unsaved beta".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    assert!(comparison_reads(&restored).is_empty());
    assert!(
        restored
            .native("quit", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    command(&mut restored, &state, "write-quit");
    let [
        DocumentRequest::Save {
            buffer_id: 8,
            sequence,
            ..
        },
    ] = restored.documents.requests()[..]
    else {
        panic!("expected only the offscreen worktree document to be saved")
    };
    assert!(restored.active_git_project());
    restored
        .apply_document(
            DocumentEvent::Saved {
                buffer_id: 8,
                sequence,
                version: 2,
            },
            &state,
        )
        .unwrap();
    assert!(!restored.active_git_project());
}

#[test]
fn restoring_git_reconnects_the_sidebar_to_the_selected_file() {
    let (mut workbench, mut state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    let restored = restore_two_file_project(&workbench, &mut state);
    assert!(restored.git_sidebar_focused());
    let [read] = comparison_reads(&restored).try_into().unwrap();
    assert_eq!(read.3.path, "beta.txt");
    assert_eq!(
        restored.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
}

#[test]
fn configured_directions_place_the_sidebar_and_reopen_the_diff_on_different_axes() {
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let mut catalog = BindingCatalog::default();
    catalog.status.view_options.insert(
        "git".into(),
        json!({"sidebar-side":"down", "split-direction":"left"}),
    );
    workbench.set_catalog(catalog);
    let state = SessionSnapshot::default();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["main.rs"],
    );
    let sidebar = workbench.active_pane().unwrap().view_id;
    let area = |workbench: &Workbench| {
        workbench
            .pane_rectangles(100, 24)
            .into_iter()
            .find(|(pane, _)| pane.view_id == sidebar)
            .unwrap()
            .1
    };
    assert!(area(&workbench).y > 0);
    workbench.render(&state, 100, 24).unwrap();
    command(&mut workbench, &state, "stack.move-up");
    command(&mut workbench, &state, "git-sidebar.open");
    assert!(workbench.active_git_project());
    let (_, right) = workbench
        .pane_rectangles(100, 24)
        .into_iter()
        .find(|(pane, _)| workbench.git_sidebar_pane(pane.view_id))
        .unwrap();
    assert!(right.x > 0);
}

#[test]
fn a_missing_diff_is_rebuilt_opposite_the_sidebar() {
    let (mut workbench, state) = open_two_file_project_diff();
    let mut catalog = BindingCatalog::default();
    catalog.status.view_options.insert(
        "git".into(),
        json!({"sidebar-side":"down","split-direction":"left"}),
    );
    workbench.set_catalog(catalog);
    let sidebar = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "git-sidebar.open");
    command(&mut workbench, &state, "quit");
    workbench.focus_pane(sidebar);
    command(&mut workbench, &state, "data.move-down");
    assert!(workbench.git_sidebar_focused());
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(read.3.path, "beta.txt");
    publish_project_file(&mut workbench, &state, &read, 8, "base", "live");
    let diff = project_pane(&workbench);
    assert_eq!(diff.buffer_id, 8);
    let panes = workbench.pane_rectangles(160, 40);
    let area = |id| panes.iter().find(|(pane, _)| pane.view_id == id).unwrap().1;
    assert!(area(diff.view_id).y < area(sidebar).y);
    assert_eq!(area(diff.view_id).x, area(sidebar).x);
}

#[test]
fn enter_focuses_the_selected_file_and_quit_keeps_the_sidebar() {
    let (mut workbench, state) = open_two_file_project_diff();
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "data.move-down",
        "Next item",
        zess_plugin::CommandScope::focused(&["data"]),
        CommandImplementation::Native,
    );
    registry.binding("data", "normal", &["j"], "data.move-down");
    registry.command(
        "git.sidebar.open",
        "Open file",
        zess_plugin::CommandScope::focused(&["git-sidebar"]),
        HostRequest::Action {
            name: "git-sidebar.open".into(),
            argument: Value::Null,
        },
    );
    registry.binding("git-sidebar", "normal", &["Enter"], "git.sidebar.open");
    workbench.set_catalog(registry.binding_catalog());
    let sidebar = workbench.active_pane().unwrap().view_id;
    workbench.key("j", &state, 100).unwrap();
    assert!(workbench.git_sidebar_focused());
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    workbench.key("Enter", &state, 100).unwrap();
    assert!(workbench.active_git_project());
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 8);
    modal_diff_bindings(&mut workbench);
    for key in [":", "q", "Enter"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(!workbench.git_project_visible());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert!(workbench.git_sidebar_pane(sidebar));
}

#[test]
fn the_sidebar_reveals_the_original_diff_after_moving_into_its_stack() {
    let (mut workbench, state) = open_two_file_project_diff();
    let diff = workbench
        .stack_top(project_pane(&workbench).view_id)
        .unwrap();
    command(&mut workbench, &state, "stack.move-right");
    assert!(workbench.git_sidebar_focused());
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);

    command(&mut workbench, &state, "data.move-down");
    assert!(!workbench.git_project_visible());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
    command(&mut workbench, &state, "git-sidebar.open");
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 2);
    assert!(workbench.active_git_project());
    let pane = workbench.active_pane().unwrap();
    assert_eq!(workbench.stack_top(pane.view_id), Some(diff));
    assert_eq!(pane.buffer_id, 8);
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn a_background_diff_load_keeps_its_original_pane_and_the_current_focus() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    workbench.split_pane(Axis::Vertical, &state).unwrap();
    let source = workbench.active_pane().unwrap();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    workbench.focus_pane(1);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["note.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &read, 8, "base", "live");
    assert_eq!(
        workbench.active_pane(),
        Some(DocumentPane {
            view_id: 1,
            buffer_id: 7
        })
    );
    assert_eq!(
        project_pane(&workbench),
        DocumentPane {
            view_id: source.view_id,
            buffer_id: 8
        }
    );
}

#[test]
fn closing_the_sidebar_keeps_the_project_diff_subscription_until_the_diff_closes() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    command(&mut workbench, &state, "quit");
    assert!(workbench.active_git_project());
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 1);
    show_project_file(&mut workbench, &state, &alpha, 7, "old", "live");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(beta.0, alpha.0);
    assert_eq!(beta.3.path, "beta.txt");
    show_project_file(&mut workbench, &state, &beta, 8, "other", "second");
    assert_eq!(workbench.git_save_targets(), vec![7, 8]);
    command(&mut workbench, &state, "git-diff.stage-hunk");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, .. }]
    ));
    command(&mut workbench, &state, "quit");
    assert!(!workbench.git_sidebar_subscription(alpha.0));
}

#[test]
fn project_diff_and_sidebar_follow_navigation_in_both_directions() {
    let (mut workbench, state) = open_two_file_project_diff();
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert!(hit(&frame, "alpha live").1 < hit(&frame, "beta live").1);
    let (column, row) = hit(&frame, "alpha live");
    assert_eq!(span_at(&frame, column, row).style, "selection");
    assert_inline_diff(&frame, "alpha ", "base", "diff.deleted");
    assert_inline_diff(&frame, "alpha ", "live", "diff.added");
    for key in ":git.diff.layout.split".chars() {
        workbench.key(&key.to_string(), &state, 100).unwrap();
    }
    workbench.key("Enter", &state, 100).unwrap();
    assert!(!workbench.editor.prompt_active());
    assert!(workbench.git_sidebar_focused());
    let split = workbench.render(&state, 100, 12).unwrap();
    let (before_column, before_row) = hit(&split, "alpha base");
    let (after_column, after_row) = hit(&split, "alpha live");
    assert_eq!(before_row, after_row);
    assert!(before_column < after_column);
    assert_inline_diff(&split, "alpha ", "base", "diff.deleted");
    assert_inline_diff(&split, "alpha ", "live", "diff.added");
    for key in ["space", "g", "s"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    let split = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&split, "alpha base"), (before_column, before_row));
    assert_eq!(hit(&split, "alpha live"), (after_column, after_row));
    for key in ["space", "g", "v"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    let unified = workbench.render(&state, 100, 12).unwrap();
    assert!(hit(&unified, "alpha base").1 < hit(&unified, "alpha live").1);
    command(&mut workbench, &state, "data.move-down");
    assert!(workbench.git_sidebar_focused());
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(hit(&frame, "beta live").1, 2);
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "alpha.txt",
    );
    assert!(workbench.git_sidebar_focused());
    assert_eq!(project_pane(&workbench).buffer_id, 7);
    command(&mut workbench, &state, "focus-right");

    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha live",
    );
    assert!(!workbench.git_sidebar_focused());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert!(comparison_reads(&workbench).is_empty());
    assert!(workbench.documents.requests().is_empty());

    assert!(workbench.active_git_baseline().is_some());
    for key in ["j", "space", "a"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 8, .. }]
    ));
    command(&mut workbench, &state, "move-up");
    assert!(workbench.active_git_baseline().is_some());
    command(&mut workbench, &state, "move-up");
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    workbench.render(&state, 100, 12).unwrap();
    command(&mut workbench, &state, "page-half-down");
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:beta.txt")
    );
}

#[test]
fn closing_a_project_outline_in_its_own_stack_closes_the_pane() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    let panes = workbench.panes.as_ref().unwrap().panes();
    command(&mut workbench, &state, "git-project-symbols");
    command(&mut workbench, &state, "stack.split-right");
    assert!(workbench.pages.has_multi_buffer_outline());
    assert_eq!(
        workbench.panes.as_ref().unwrap().panes().len(),
        panes.len() + 1
    );

    command(&mut workbench, &state, "git-project-symbols.close");
    assert_eq!(workbench.panes.as_ref().unwrap().panes(), panes);
}

#[test]
fn opening_the_outline_from_a_project_file_includes_symbols_from_other_files() {
    let (mut workbench, state) = open_two_file_project_diff();
    command(&mut workbench, &state, "data.move-down");
    assert_eq!(project_pane(&workbench).buffer_id, 8);
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    for key in ["space", "o"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    assert_eq!(workbench.pages.kind(), Some("outline"));
    let (subscription, targets) = workbench
        .pages
        .take_requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::ProjectSymbols {
                        subscription_id,
                        targets,
                    },
            } => Some((subscription_id, targets)),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        targets
            .iter()
            .map(|(_, target)| target.path.as_str())
            .collect::<Vec<_>>(),
        ["alpha.txt", "beta.txt"]
    );
    let symbols = targets
        .into_iter()
        .flat_map(|(side, target)| {
            [("parent", 0), ("child", 1)].map(|(name, depth)| ProjectSymbol {
                side,
                target: target.clone(),
                source: zess_plugin::SymbolSourceFingerprint([1; 16]),
                symbol: zess_plugin::OutlineSymbol {
                    id: name.into(),
                    name: name.into(),
                    kind: "item".into(),
                    line: depth,
                    column: 0,
                    depth,
                },
            })
        })
        .collect();
    publish_git_update(
        &mut workbench,
        &state,
        subscription,
        0,
        ResourceUpdateKind::ProjectSymbols(symbols),
        Vec::new(),
        None,
    );
    assert!(workbench.key("Tab", &state, 100).unwrap().is_empty());
    let frame = workbench.render(&state, 100, 12).unwrap();
    hit(&frame, "alpha.txt:1  item parent");
    hit(&frame, "beta.txt:2  item child");
    assert!(!frame.rows.iter().any(|row| {
        row.spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>()
            .contains("alpha.txt:2")
    }));
    assert!(workbench.key("Enter", &state, 100).unwrap().is_empty());
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(read.3.path, "alpha.txt");
}

#[test]
fn project_diff_navigates_syntax_objects_on_the_focused_source_side() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["note.rs"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        8,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot(&read.3.path, &"a".repeat(40), "\nfn previous() {}\n"),
        },
    );
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 8,
                version: 1,
                modified: false,
                readonly: false,
                language: Some("rust".into()),
                path: None,
                text: "\nfn current() {}\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    command(&mut workbench, &state, "git-diff.toggle-layout");
    workbench.render(&state, 100, 12).unwrap();

    for (direction, baseline, expected) in [
        ("focus-right", false, "fn current() {}"),
        ("focus-left", true, "fn previous() {}"),
    ] {
        command(&mut workbench, &state, direction);
        assert_eq!(workbench.active_git_baseline().is_some(), baseline);
        command(&mut workbench, &state, "goto-file-start");
        command(&mut workbench, &state, "goto-next-function");
        command(&mut workbench, &state, "yank");
        let mut document = workbench.documents.draft("");
        document.execute(1, TextCommand::PasteBefore).unwrap();
        assert_eq!(document.text(), expected);
    }
}

#[test]
fn project_diff_text_object_hints_follow_the_focused_source_side() {
    let state = SessionSnapshot::default();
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
        &["note.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 8, "before\n", "after\n");
    for (direction, side) in [("focus-right", "after"), ("focus-left", "before")] {
        command(&mut workbench, &state, direction);
        for key in ["m", "i"] {
            workbench.key(key, &state, 100).unwrap();
        }
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert!(frame.prompt.is_empty());
        hit(&frame, "Match inside");

        for key in ["w", "y"] {
            workbench.key(key, &state, 100).unwrap();
        }
        let mut document = workbench.documents.draft("");
        document.execute(1, TextCommand::PasteBefore).unwrap();
        assert_eq!(document.text(), side);
        assert!(
            !workbench
                .render(&state, 100, 12)
                .unwrap()
                .rows
                .iter()
                .flat_map(|row| &row.spans)
                .any(|span| span.text.trim() == "Match inside")
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The split and replacement share one workspace so each snapshot can be checked at the moment its last view closes."
)]
fn a_split_keeps_the_replaced_staged_snapshot_until_the_split_closes() {
    let mut state = SessionSnapshot::default();
    state.workspace.buffers.push(7);
    state.workspace.current = Some(7);
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    workbench.documents.open(7);
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 7,
                version: 1,
                modified: false,
                readonly: false,
                language: None,
                path: None,
                text: "workspace\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Staged,
        &["note.txt"],
    );
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &first, 8, "base\n", "first index\n");
    assert!(workbench.retire_unused_git_documents(&state).is_empty());
    assert_eq!(
        workbench
            .workspace_view(&state)
            .text_panes
            .unwrap()
            .active()
            .buffer_id,
        7
    );
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    let (_, split) = workbench.panes.as_mut().unwrap().split(Axis::Vertical);
    assert_eq!(split.buffer_id, 8);
    workbench.panes.as_mut().unwrap().focus(1);

    workbench.invalidate_git_sidebar_comparison(None);
    workbench.refresh_open_git_project(&state);
    let [refreshed] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &refreshed,
        9,
        "base\n",
        "new index\n",
    );
    assert!(workbench.retire_unused_git_documents(&state).is_empty());
    assert_eq!(workbench.documents.text(8).unwrap().text(), "first index\n");
    assert!(workbench.close_pane(split.view_id));
    assert!(matches!(
        workbench.retire_unused_git_documents(&state).as_slice(),
        [Effect::Command(CommandAction::ClosePageDocument {
            buffer_id: 8,
            force: false
        })]
    ));
    assert!(workbench.documents.text(8).is_none());
    assert!(workbench.documents.text(9).is_some());

    command(&mut workbench, &state, "quit");
    assert!(matches!(
        workbench.retire_unused_git_documents(&state).as_slice(),
        [Effect::Command(CommandAction::ClosePageDocument {
            buffer_id: 9,
            force: false
        })]
    ));
    assert!(workbench.documents.text(9).is_none());
    assert_eq!(workbench.documents.text(7).unwrap().text(), "workspace\n");
    assert!(workbench.documents.requests().is_empty());

    publish_comparison(
        &mut workbench,
        &state,
        &refreshed,
        10,
        GitComparison::Staged {
            target: refreshed.3.clone(),
            baseline: "base\n".into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    assert!(matches!(
        workbench.retire_unused_git_documents(&state).as_slice(),
        [Effect::Command(CommandAction::ClosePageDocument {
            buffer_id: 10,
            force: false
        })]
    ));
    assert!(workbench.documents.requests().is_empty());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The same staged symbol is selected before and after a stale result so the test can follow focus, refreshed identity, and the eventual source line."
)]
fn reselecting_a_stale_project_symbol_jumps_to_its_refreshed_staged_source_line() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 6)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &["a.rs", "z.rs"], &["z.rs"], &["a.rs"]),
        &[],
    );
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &first,
        7,
        "old a\n",
        &format!("fn duplicate() {{}}\n{}", "// context\n".repeat(50)),
    );
    assert!(comparison_reads(&workbench).is_empty());
    assert!(workbench.git_sidebar_focused());

    for key in ["space", "s"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    let (symbols_id, targets) = workbench
        .pages
        .take_requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::ProjectSymbols {
                        subscription_id,
                        targets,
                    },
            } => Some((subscription_id, targets)),
            _ => None,
        })
        .expect("expected a symbol scan covering both Project Diff files");
    assert_eq!(
        targets
            .iter()
            .map(|(side, target)| (*side, target.path.as_str()))
            .collect::<Vec<_>>(),
        [(DiffSide::Unstaged, "a.rs"), (DiffSide::Staged, "z.rs")]
    );
    let symbols = targets
        .into_iter()
        .enumerate()
        .map(|(index, (side, target))| ProjectSymbol {
            side,
            target,
            source: zess_plugin::SymbolSourceFingerprint(
                [u8::try_from(index).expect("the fixture document count fits the fingerprint byte");
                    16],
            ),
            symbol: zess_plugin::OutlineSymbol {
                id: "function:duplicate".into(),
                name: "duplicate".into(),
                kind: "function_item".into(),
                line: index * 11,
                column: 0,
                depth: 0,
            },
        })
        .collect::<Vec<_>>();
    publish_git_update(
        &mut workbench,
        &state,
        symbols_id,
        0,
        ResourceUpdateKind::ProjectSymbols(symbols.clone()),
        Vec::new(),
        None,
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    hit(&frame, "a.rs:1  function_item duplicate");
    hit(&frame, "z.rs:12  function_item duplicate");
    workbench.pages.filter(Some(&PageFilter {
        kind: FilterKind::Plain,
        text: "z.rs".into(),
    }));
    assert!(workbench.key("Enter", &state, 100).unwrap().is_empty());
    let [second] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(second.2, DiffSide::Staged);
    assert_eq!(second.3.path, "z.rs");
    let rejected = publish_git_update(
        &mut workbench,
        &state,
        second.0,
        second.1,
        ResourceUpdateKind::GitComparison(GitComparisonOutcome::Unavailable(
            GitComparisonUnavailable::Failed {
                error: zess_error::ErrorReport::message("The source has changed"),
            },
        )),
        Vec::new(),
        None,
    );
    assert!(matches!(rejected.as_slice(), [Effect::Notice(_)]));
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:a.rs")
    );
    let refreshed = workbench.pages.subscription().unwrap();
    assert_ne!(refreshed, symbols_id);
    assert!(
        workbench
            .pages
            .take_requests()
            .iter()
            .any(|message| matches!(
                message, ClientMessage::Resource {
                    request: ResourceRequest::ProjectSymbols { subscription_id, .. }
                } if *subscription_id == refreshed
            ))
    );
    let mut symbols = symbols;
    symbols[1].symbol.line = 12;
    symbols[1].source = zess_plugin::SymbolSourceFingerprint([2; 16]);
    publish_git_update(
        &mut workbench,
        &state,
        refreshed,
        0,
        ResourceUpdateKind::ProjectSymbols(symbols),
        Vec::new(),
        None,
    );
    assert!(workbench.key("Enter", &state, 100).unwrap().is_empty());
    let [second] = comparison_reads(&workbench).try_into().unwrap();
    let context = format!(
        "{}fn duplicate() {{}}\n{}",
        "// leading context\n".repeat(11),
        "// trailing context\n".repeat(8)
    );
    publish_git_update(
        &mut workbench,
        &state,
        second.0,
        second.1,
        ResourceUpdateKind::GitComparison(GitComparisonOutcome::Symbol {
            document: GitComparisonDocument {
                buffer_id: 8,
                comparison: GitComparison::Staged {
                    target: second.3,
                    baseline: format!("old z\n{context}old tail"),
                    patch_revision: None,
                    hunks: Vec::new(),
                },
            },
            version: 1,
        }),
        Vec::new(),
        None,
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 8,
                version: 1,
                modified: false,
                readonly: true,
                language: Some("rust".into()),
                path: None,
                text: format!("new z\n{context}new tail"),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_git_comparison();
        let frame = workbench.render(&state, 100, 12).unwrap();
        if frame.rows.iter().any(|row| {
            row.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
                .contains("fn duplicate() {}")
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "hidden symbol was not revealed"
        );
        std::thread::yield_now();
    }
    assert!(workbench.active_git_project());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert_eq!(workbench.documents.position(8, 1).unwrap().0, 12);
    assert!(workbench.documents.text(8).unwrap().readonly());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:z.rs")
    );
}

#[test]
fn staging_a_project_hunk_moves_to_the_next_change_only_after_success() {
    for succeeds in [false, true] {
        let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(
            &mut workbench,
            &state,
            &read,
            7,
            "first\ncontext\nsecond\n",
            "new first\ncontext\nnew second\n",
        );
        project_frame_with_deletion(&mut workbench, &state, "first");
        command(&mut workbench, &state, "git-sidebar.focus-editor");
        command(&mut workbench, &state, "git-diff.stage-hunk");
        let [
            DocumentRequest::Stage {
                buffer_id,
                sequence,
                version,
                ..
            },
        ] = workbench.documents.requests()[..]
        else {
            panic!("expected a stage request")
        };
        assert_eq!(workbench.documents.position(7, 1).unwrap().0, 0);

        let receipt = if succeeds {
            let written = index_snapshot("alpha.txt", "written", "new first\ncontext\nsecond\n");
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                index: written.index,
                text: written.text,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &["alpha.txt"], &["alpha.txt"], &["alpha.txt"]),
                    None,
                )),
            }
        } else {
            DocumentEvent::Failed {
                buffer_id,
                sequence,
                error: zess_error::ErrorReport::message("index changed"),
            }
        };
        workbench.apply_document(receipt, &state).unwrap();
        assert_eq!(
            workbench.documents.position(7, 1).unwrap().0,
            if succeeds { 2 } else { 0 }
        );
    }
}

#[test]
fn staging_the_only_hunk_keeps_the_cursor_on_its_line_in_the_staged_document() {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["a.txt"];
    let before = git_worktree_snapshot(&state, &files, &[], &files);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        before.clone(),
        &[],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let context = "unchanged\n".repeat(30);
    let old = format!("{context}old ending\n");
    let new = format!("{context}new ending\n");
    publish_project_file(&mut workbench, &state, &read, 7, &old, &new);
    let frame = project_frame_with_deletion(&mut workbench, &state, "old ending");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "new ending",
    );
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 30);
    command(&mut workbench, &state, "git-diff.stage-hunk");
    let [
        DocumentRequest::Stage {
            buffer_id,
            sequence,
            version,
            ..
        },
    ] = workbench.documents.requests()[..]
    else {
        panic!("the last hunk should produce a stage request");
    };
    let written = index_snapshot("a.txt", "written", &new);
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                index: written.index,
                text: written.text,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &files, &files, &[]),
                    Some(&before),
                )),
            },
            &state,
        )
        .unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(staged.2, DiffSide::Staged);
    publish_project_file(&mut workbench, &state, &staged, 9, &old, &new);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        workbench.poll_git_comparison();
        let frame = workbench.render(&state, 100, 12).unwrap();
        if frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.style == "added.marker.staged")
        {
            assert_eq!(frame.cursor.unwrap().1, hit(&frame, "new ending").1);
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 9);
    assert_eq!(workbench.documents.position(9, 1).unwrap().0, 30);
}

#[test]
fn staging_the_last_hunk_of_a_file_skips_staged_files_while_loading_the_next_change() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    let files = ["a.txt", "b.txt", "c.txt"];
    let before = git_worktree_snapshot(&state, &files, &["b.txt"], &["a.txt", "c.txt"]);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        before.clone(),
        &[],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 7, "old a\n", "new a\n");
    command(&mut workbench, &state, "git-sidebar.focus-editor");
    command(&mut workbench, &state, "git-diff.stage-hunk");
    let [
        DocumentRequest::Stage {
            buffer_id,
            sequence,
            version,
            ..
        },
    ] = workbench.documents.requests()[..]
    else {
        panic!("expected a stage request")
    };
    let written = index_snapshot("a.txt", "written", "new a\n");
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                index: written.index,
                text: written.text,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &files, &["a.txt", "b.txt"], &["c.txt"]),
                    Some(&before),
                )),
            },
            &state,
        )
        .unwrap();
    workbench.poll_git_comparison();
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert!(hit(&frame, "old a").1 < hit(&frame, "new a").1);
    let reads = comparison_reads(&workbench);
    let last = reads.iter().find(|read| read.3.path == "c.txt").unwrap();
    assert_eq!(
        (last.2, last.3.path.as_str()),
        (DiffSide::Unstaged, "c.txt")
    );
    publish_project_file(
        &mut workbench,
        &state,
        last,
        9,
        "heading\nold c\n",
        "heading\nnew c\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "old c");
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 9);
    assert_eq!(workbench.documents.position(9, 1).unwrap().0, 1);
}

#[test]
fn counted_hunk_navigation_skips_an_unavailable_file_and_keeps_the_staged_comparison() {
    let state = SessionSnapshot::default();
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
        DiffSide::Staged,
        &["a.rs", "binary.dat", "z.rs"],
    );
    let [first] = comparison_reads(&workbench).try_into().unwrap();
    let mut context = String::new();
    for line in 1..=26 {
        writeln!(context, "context {line}").unwrap();
    }
    publish_project_file(
        &mut workbench,
        &state,
        &first,
        7,
        &format!("old first\n{context}old second\n"),
        &format!("new first\n{context}new second\n"),
    );
    project_frame_with_deletion(&mut workbench, &state, "old first");
    let mut reads = comparison_reads(&workbench);
    command(&mut workbench, &state, "focus-right");

    for key in ["2", "]", "g"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 7);
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 0);
    reads.extend(comparison_reads(&workbench));
    let binary = reads
        .iter()
        .find(|read| read.3.path == "binary.dat")
        .unwrap();
    assert_eq!(binary.2, DiffSide::Staged);
    publish_comparison_outcome(
        &mut workbench,
        &state,
        binary,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    workbench.poll_git_comparison();
    reads.extend(comparison_reads(&workbench));
    let [_, last] = reads.try_into().unwrap();
    assert_eq!(last.3.path, "z.rs");
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 7);

    publish_project_file(
        &mut workbench,
        &state,
        &last,
        8,
        "header\nold target\n",
        "header\nnew target\n",
    );
    project_frame_with_deletion(&mut workbench, &state, "old target");
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 8);
    assert_eq!(workbench.documents.position(8, 1).unwrap().0, 1);
    assert!(workbench.documents.text(8).unwrap().readonly());
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:z.rs")
    );
    for (prefix, key, buffer, line) in [("[", "g", 7, 27), ("[", "G", 7, 0), ("]", "G", 8, 1)] {
        for key in [prefix, key] {
            assert!(workbench.key(key, &state, 100).unwrap().is_empty());
        }
        assert_eq!(workbench.active_document(&state).unwrap().buffer_id, buffer);
        assert_eq!(workbench.documents.position(buffer, 1).unwrap().0, line);
    }
}

#[test]
fn project_diff_uses_escape_for_editor_modes_and_quit_for_the_comparison() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    modal_diff_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["note.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &read, 8, "base\n", "live\n");
    command(&mut workbench, &state, "focus-right");

    for (key, mode) in [
        ("i", "insert"),
        ("!", "insert"),
        ("Esc", "normal"),
        ("v", "select"),
        ("Esc", "normal"),
        ("Esc", "normal"),
    ] {
        workbench.key(key, &state, 100).unwrap();
        assert!(workbench.active_git_comparison());
        assert_eq!(workbench.documents.mode(8, 1), Some(mode));
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert!(frame.cursor.is_some());
        assert_eq!(frame.cursor_shape, zess_ui::CursorShape::for_mode(mode));
    }
    assert_eq!(workbench.documents.text(8).unwrap().text(), "!live\n");

    command(&mut workbench, &state, "focus-left");
    let effects = workbench.key("i", &state, 100).unwrap();
    assert!(effects.iter().any(
        |effect| matches!(effect, Effect::Notice(message) if message == "buffer is read-only"),
    ));
    for key in ["Esc", ":", "Esc"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(workbench.active_git_comparison());
    assert!(!workbench.editor.prompt_active());
    assert_eq!(workbench.active_git_baseline().unwrap().0.text(), "base\n");

    workbench.key(":", &state, 100).unwrap();
    workbench.key("q", &state, 100).unwrap();
    assert!(workbench.key("Enter", &state, 100).is_err());
    assert!(workbench.active_git_comparison());
    assert_eq!(workbench.documents.text(8).unwrap().text(), "!live\n");

    let actions = command(&mut workbench, &state, "quit!");
    assert!(matches!(
        actions.as_slice(),
        [Effect::Command(CommandAction::DiscardDocument {
            buffer_id: 8
        })]
    ));
    assert!(!workbench.active_git_comparison());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);

    command(&mut workbench, &state, "git.diff");
    assert!(workbench.active_git_comparison());
    assert!(workbench.active_document(&state).is_none());
    for key in [":", "q", "Enter"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(!workbench.active_git_comparison());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
}

#[test]
fn escape_ends_a_raw_diff_range_and_quit_returns_to_the_browser() {
    let (mut workbench, state) = browser();
    modal_diff_bindings(&mut workbench);
    publish(
        &mut workbench,
        &state,
        PreviewContent::Diff {
            text: concat!(
                "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n",
                "@@ -1 +1 @@\n-before\n+after\n",
            )
            .into(),
        },
        true,
    );
    command(&mut workbench, &state, "diff.range-selection");
    command(&mut workbench, &state, "diff.move-next");
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["-before", "+after"]);
    for _ in 0..2 {
        workbench.key("Esc", &state, 100).unwrap();
        assert_eq!(workbench.pages.kind(), Some("diff"));
        let frame = workbench.render(&state, 100, 18).unwrap();
        assert_eq!(selected(&frame), ["+after"]);
    }
    for key in [":", "q", "Enter"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(workbench.pages.kind(), Some("git"));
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
        options: json!({"git-view": "tree"}),
        item_filter_domain: zess_plugin::ItemFilterDomain::default(),
        ..git_file_metadata(&workbench, subscription_id)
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
                patch_revision: None,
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

#[test]
fn scrolling_a_diff_reveals_the_selected_file_in_a_short_inactive_sidebar() {
    let (mut workbench, state) = project_diff_with_collapsed_sidebar_directory();
    let sidebar = workbench.active_pane().unwrap().view_id;
    command(&mut workbench, &state, "hsplit");
    let focused = workbench.active_pane();
    let frame = workbench.render(&state, 100, 10).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha live",
    );
    assert_eq!(workbench.active_pane(), focused);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("directory:z")
    );

    workbench.focus_pane(sidebar);
    let frame = workbench.render(&state, 100, 10).unwrap();
    let (_, area) = workbench
        .pane_rectangles(100, 10)
        .into_iter()
        .find(|(pane, _)| pane.view_id == sidebar)
        .unwrap();
    assert!(frame.rows.iter().enumerate().any(|(row, line)| {
        let text: String = line.spans.iter().map(|span| span.text.as_str()).collect();
        text.find("beta.txt")
            .is_some_and(|offset| area.contains(text[..offset].width(), row))
    }));
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:z/beta.txt")
    );
}

#[test]
fn project_diff_reveals_a_collapsed_sidebar_file_when_scrolling_into_it() {
    let (mut workbench, state) = project_diff_with_collapsed_sidebar_directory();
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    workbench.activate_git_project();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("directory:z")
    );
    workbench.pages.take_requests();

    command(&mut workbench, &state, "focus-right");
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::ScrollDown,
        "alpha live",
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:z/beta.txt"),
    );
    assert!(workbench.pages.take_requests().into_iter().any(|message| matches!(
        message,
        ClientMessage::Resource {
            request: ResourceRequest::Update { input, event: ResourceEvent::Select { .. }, .. },
        } if input.selection.primary.as_deref() == Some("file:z/beta.txt")
    )));
}

#[test]
fn removing_the_top_project_diff_file_keeps_the_active_file_cursor() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha old\n",
        "alpha live\n",
    );
    workbench.render(&state, 100, 12).unwrap();
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &beta,
        8,
        "heading\nbeta old\nending\n",
        "heading\nbeta live\nending\n",
    );
    let before = project_frame_with_deletion(&mut workbench, &state, "beta old");
    command(&mut workbench, &state, "focus-right");
    mouse(
        &mut workbench,
        &state,
        &before,
        MouseKind::Press,
        "beta live",
    );
    let pane = workbench.active_pane().unwrap();
    assert_eq!(pane.buffer_id, 8);
    let position = workbench
        .documents
        .position(pane.buffer_id, pane.view_id)
        .unwrap();
    assert_eq!(position.0, 1);

    let subscription = workbench
        .git
        .as_ref()
        .unwrap()
        .pages
        .subscription()
        .unwrap();
    let generation = sidebar_generation(&workbench);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["beta.txt"],
    );
    workbench.poll_git_comparison();
    let after = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(workbench.active_pane(), Some(pane));
    assert_eq!(
        workbench.documents.position(pane.buffer_id, pane.view_id),
        Some(position)
    );
    assert_eq!(hit(&after, "beta live").1, after.cursor.unwrap().1);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The combined layout shows staged, unstaged, and overlapping hunks so each visible row can be exercised against the corresponding comparison."
)]
fn project_diff_routes_visible_hunks_to_their_git_comparisons() {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(&state, &["note.txt"], &["note.txt"], &["note.txt"]),
        &[],
    );
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(unstaged.2, DiffSide::Unstaged);
    let head = "old staged line\ncontext a\nold unstaged line\ncontext b\nreverted line\n";
    let index = "new staged line\ncontext a\nold unstaged line\ncontext b\nindex only line\n";
    let live = "new staged line\ncontext a\nnew unstaged line\ncontext b\nreverted line\n";
    publish_project_file(&mut workbench, &state, &unstaged, 7, index, live);
    workbench.render(&state, 100, 20).unwrap();
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(staged.2, DiffSide::Staged);
    publish_comparison(
        &mut workbench,
        &state,
        &staged,
        9,
        GitComparison::Staged {
            target: staged.3.clone(),
            baseline: head.into(),
            patch_revision: Some(7),
            hunks: vec![
                StagedHunk {
                    change: zess_git::LineChange {
                        original: 0..1,
                        modified: 0..1,
                    },
                    rows: PatchRow(3)..=PatchRow(4),
                },
                StagedHunk {
                    change: zess_git::LineChange {
                        original: 4..5,
                        modified: 4..5,
                    },
                    rows: PatchRow(8)..=PatchRow(9),
                },
            ],
        },
    );
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 9,
                version: 1,
                modified: false,
                readonly: true,
                language: None,
                path: None,
                text: index.into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    let frame =
        project_frame_with_deletion_at_height(&mut workbench, &state, "old staged line", 20);
    let staged_row = hit(&frame, "new staged line").1;
    let unstaged_row = hit(&frame, "new unstaged line").1;
    let overlap_row = hit(&frame, "reverted line").1;
    assert!(staged_row < unstaged_row && unstaged_row < overlap_row);
    assert_eq!(
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .filter(|span| { span.style == "status" && span.text.trim() == "note.txt" })
            .count(),
        1
    );
    assert!(
        !frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains("index only line"))
    );

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "new staged line",
    );
    for key in ["v", "j", "j"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(workbench.git_selection_side(&state).is_none());
    assert!(
        workbench
            .native("diff.apply-selection", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    for key in ["k", "space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(matches!(
        workbench.key("u", &state, 100).unwrap().as_slice(),
        [Effect::Command(CommandAction::ApplyPagePatch { subscription_id, request })]
            if *subscription_id == subscription && request.revision == 7
                && request.target == staged.3
                && request.rows == [PatchRow(3)..=PatchRow(4)]
    ));
    workbench.key("k", &state, 100).unwrap();
    command(&mut workbench, &state, "escape");
    for baseline in [false, true] {
        if baseline {
            workbench.key("k", &state, 100).unwrap();
        }
        assert_eq!(workbench.active_git_baseline().is_some(), baseline);
        assert!(matches!(
            command(&mut workbench, &state, "git-diff.unstage-hunk").as_slice(),
            [Effect::Command(CommandAction::ApplyPagePatch { subscription_id, request })]
                if *subscription_id == subscription && request.revision == 7
                    && request.target == staged.3
                    && request.rows == [PatchRow(3)..=PatchRow(4)]
        ));
    }
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "new unstaged line",
    );
    workbench.documents.requests();
    command(&mut workbench, &state, "git-diff.stage-hunk");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, request, .. }]
            if request.lines == std::slice::from_ref(&(2..=2)) && request.index == index_snapshot("note.txt", &"a".repeat(40), index).index
    ));

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "reverted line",
    );
    assert!(command(&mut workbench, &state, "git-diff.show-staged").is_empty());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 9);
    let staged_frame = workbench.render(&state, 100, 20).unwrap();
    hit(&staged_frame, "index only line");
    command(&mut workbench, &state, "git-diff.show-staged");
    let frame = workbench.render(&state, 100, 20).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "reverted line",
    );
    assert!(command(&mut workbench, &state, "git-diff.show-unstaged").is_empty());
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    let unstaged_frame = workbench.render(&state, 100, 20).unwrap();
    assert!(hit(&unstaged_frame, "index only line").1 < hit(&unstaged_frame, "reverted line").1);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:note.txt")
    );
}

#[test]
fn staging_the_active_file_preserves_its_caret_and_the_other_comparisons() {
    let mut state = SessionSnapshot::default();
    state.editor_options.mouse = true;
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
    publish_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha old\n",
        "alpha new\nsecond alpha line\n",
    );
    let _ = project_frame_with_deletion_at_height(&mut workbench, &state, "alpha old", 20);
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &beta, 8, "beta old\n", "beta new\n");
    let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "beta old", 20);

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "second alpha line",
    );
    assert_eq!(workbench.documents.position(7, 1).unwrap().0, 1);
    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        git_worktree_snapshot(
            &state,
            &["alpha.txt", "beta.txt"],
            &["alpha.txt"],
            &["beta.txt"],
        ),
        &["alpha.txt"],
    );
    let [staged] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(staged.2, DiffSide::Staged);
    assert_eq!(staged.3, alpha.3);
    publish_project_file(
        &mut workbench,
        &state,
        &staged,
        9,
        "alpha old\n",
        "alpha new\nsecond alpha line\n",
    );

    let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "alpha old", 20);
    assert!(hit(&frame, "second alpha line").1 < hit(&frame, "beta new").1);
    assert_eq!(workbench.documents.position(9, 1).unwrap().0, 1);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    assert!(comparison_reads(&workbench).is_empty());
}

#[test]
fn an_updated_git_status_keeps_the_project_diffs_unsaved_worktree_text() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [unstaged] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(&mut workbench, &state, &unstaged, 7, "base\n", "on disk\n");
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "on disk");
    command(&mut workbench, &state, "insert");
    workbench.paste("unsaved ", &state).unwrap();
    command(&mut workbench, &state, "escape");
    assert_eq!(workbench.documents.modified(7), Some(true));

    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        unstaged.0,
        generation,
        git_worktree_snapshot(&state, &["note.txt"], &["note.txt"], &[]),
        &[],
    );
    let git = workbench.git.as_ref().unwrap();
    assert!(
        git.pages
            .git_sidebar_selection_has_changes(DiffSide::Staged)
    );
    assert!(
        !git.pages
            .git_sidebar_selection_has_changes(DiffSide::Unstaged)
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "unsaved on disk");

    let generation = sidebar_generation(&workbench);
    publish_project_sidebar(
        &mut workbench,
        &state,
        unstaged.0,
        generation,
        git_worktree_snapshot(&state, &[], &[], &[]),
        &[],
    );
    assert!(
        workbench
            .git
            .as_ref()
            .unwrap()
            .pages
            .primary_item()
            .is_none()
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "unsaved on disk");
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
            definition_supported: false,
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

#[test]
fn quitting_a_file_comparison_preserves_its_document_layer() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    command(&mut workbench, &state, "git.diff");
    let layer = workbench.stack_top(pane.view_id).unwrap();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot("note.txt", "index", "old"),
        },
    );
    assert!(workbench.active_git_comparison());
    assert!(command(&mut workbench, &state, "quit").is_empty());
    assert_eq!(workbench.active_document(&state), Some(pane));
    assert_eq!(workbench.stack_top(pane.view_id), Some(layer));
    assert!(!workbench.active_git_comparison());
    assert!(!workbench.git_sidebar_subscription(read.0));
}

#[test]
fn a_late_file_comparison_does_not_replace_a_new_document_visit() {
    let (mut workbench, mut state, pane) = workbench_with_a_modified_document();
    command(&mut workbench, &state, "git.diff");
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    state.buffers.push(zess_protocol::BufferSummary {
        id: 8,
        kind: BufferKind::Text {
            path: Some("/repo/other.txt".into()),
        },
        modified: false,
        definition_supported: false,
        diagnostics: None,
    });
    workbench.document_opened(pane.view_id, 8, &state);
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot("note.txt", "index", "old"),
        },
    );
    assert_eq!(
        workbench.active_document(&state),
        Some(DocumentPane {
            buffer_id: 8,
            ..pane
        })
    );
    assert!(!workbench.active_git_comparison());
    assert!(!workbench.git_sidebar_subscription(read.0));
}

fn wait_for_file_gutter_mark(
    workbench: &mut Workbench,
    state: &SessionSnapshot,
    pane: DocumentPane,
) {
    workbench.poll_syntax();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while workbench
        .git_gutter_lines(pane, state)
        .and_then(|changes| changes.line_mark(2, 0))
        .is_none()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "expected the gutter mark"
        );
        std::thread::yield_now();
        workbench.poll_syntax();
    }
}

#[test]
fn staging_a_deletion_from_the_gutter_moves_to_the_next_deletion() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    workbench.render(&state, 100, 18).unwrap();
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let path = &read.3.path;
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: read.3.clone(),
            baseline: index_snapshot(path, "initial", "first\nworktree\nlast\n"),
        },
    );
    wait_for_file_gutter_mark(&mut workbench, &state, pane);
    command(&mut workbench, &state, "git-diff.stage-hunk");
    let [
        DocumentRequest::Stage {
            buffer_id,
            sequence,
            version,
            ..
        },
    ] = workbench.documents.requests()[..]
    else {
        panic!("expected a stage request")
    };
    let written = index_snapshot(path, "written", "worktree\nlast\n");
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                index: written.index,
                text: written.text,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &[path], &[path], &[path]),
                    None,
                )),
            },
            &state,
        )
        .unwrap();
    assert_eq!(
        workbench
            .documents
            .position(buffer_id, pane.view_id)
            .unwrap()
            .0,
        1
    );
}

#[test]
fn the_gutter_keeps_its_marks_until_the_read_after_an_invalidation_finishes() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    let cold = workbench.render(&state, 100, 18).unwrap();
    let (cold_column, cold_row) = hit(&cold, "worktree");
    assert_eq!(span_at(&cold, 0, cold_row).style, "linenr");
    let [initial] = comparison_reads(&workbench).try_into().unwrap();
    let (subscription, generation, side, target, _) = &initial;
    assert_eq!(
        (*side, target.path.as_str()),
        (DiffSide::Unstaged, "note.txt")
    );
    let baseline = |oid, text| GitComparison::Unstaged {
        target: target.clone(),
        baseline: index_snapshot(&target.path, oid, text),
    };
    publish_comparison(
        &mut workbench,
        &state,
        &initial,
        pane.buffer_id,
        baseline("old", "index\n"),
    );
    wait_for_file_gutter_mark(&mut workbench, &state, pane);
    let invalidate = |workbench: &mut Workbench, generation| {
        publish_git_update(
            workbench,
            &state,
            *subscription,
            generation,
            ResourceUpdateKind::Page,
            vec![HostRequest::RefreshGitGutter],
            None,
        );
    };
    invalidate(&mut workbench, *generation);
    let [superseded] = comparison_reads(&workbench).try_into().unwrap();
    invalidate(&mut workbench, superseded.1);
    invalidate(&mut workbench, superseded.1);
    assert!(comparison_reads(&workbench).is_empty());

    publish_comparison(
        &mut workbench,
        &state,
        &superseded,
        pane.buffer_id,
        baseline("superseded", "worktree\n"),
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    let (column, row) = hit(&frame, "worktree");
    assert_eq!(column, cold_column);
    assert_eq!(span_at(&frame, 0, row).style, "diff.added.gutter");
    assert_eq!(span_at(&frame, column, row).style, "selection");
    assert!(span_at(&frame, column + 1, row).style.is_empty());
    let [fresh] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(fresh.0, *subscription);
    assert!(fresh.1 > superseded.1);
    assert_eq!((&fresh.2, &fresh.3), (side, target));

    let fresh_baseline = index_snapshot(&target.path, "fresh", "current\n");
    publish_comparison(
        &mut workbench,
        &state,
        &fresh,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: target.clone(),
            baseline: fresh_baseline.clone(),
        },
    );
    command(&mut workbench, &state, "diff.apply-selection");
    let requests = workbench.documents.requests();
    assert!(matches!(
        requests.as_slice(),
        [DocumentRequest::Stage { buffer_id, request, .. }]
            if (*buffer_id, &request.index) == (pane.buffer_id, &fresh_baseline.index)
    ));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The scenario interleaves stage receipts and delayed comparison replies for one path so it can detect a regression to an older Index baseline."
)]
fn delayed_comparisons_and_replayed_stage_receipts_keep_the_current_index_baseline() {
    let (mut workbench, state, pane) = workbench_with_a_modified_document();
    workbench.render(&state, 100, 18).unwrap();
    let [initial] = comparison_reads(&workbench).try_into().unwrap();
    let target = &initial.3;
    let baseline = index_snapshot(&target.path, "initial", "current\n");
    publish_comparison(
        &mut workbench,
        &state,
        &initial,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: target.clone(),
            baseline: baseline.clone(),
        },
    );
    wait_for_file_gutter_mark(&mut workbench, &state, pane);
    command(&mut workbench, &state, "diff.apply-selection");
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id,
            sequence,
            version,
            request,
        },
    ] = requests.as_slice()
    else {
        panic!("the modified document should stage against its published Index");
    };
    assert_eq!(
        (*buffer_id, &request.index),
        (pane.buffer_id, &baseline.index)
    );

    let (sidebar, generation) = open_git_sidebar(&mut workbench, &state);
    publish_git_update(
        &mut workbench,
        &state,
        sidebar,
        generation,
        ResourceUpdateKind::Page,
        vec![HostRequest::Action {
            name: "git.open-comparison".into(),
            argument: json!({ "side": "unstaged", "path": &target.path }),
        }],
        None,
    );
    let [earlier] = comparison_reads(&workbench).try_into().unwrap();
    let written = index_snapshot(&target.path, "written", "staged\n");
    let stage_base = git_worktree_snapshot(&state, &[&target.path], &[], &[&target.path]);
    let stage_after = git_worktree_snapshot(&state, &[&target.path], &[&target.path], &[]);
    assert!(
        workbench
            .pages
            .publish_git_worktree(stage_after.clone())
            .is_some()
    );
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id: pane.buffer_id,
                sequence: *sequence,
                version: *version,
                index: written.index.clone(),
                text: written.text.clone(),
                git_worktree: Ok(git_stage_update(stage_after, Some(&stage_base))),
            },
            &state,
        )
        .unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &earlier,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: target.clone(),
            baseline: index_snapshot(&target.path, "late", "stale\n"),
        },
    );
    let [retried] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!((retried.0, &retried.3), (sidebar, target));
    assert!(retried.1 > earlier.1);

    command(&mut workbench, &state, "focus-right");
    command(&mut workbench, &state, "diff.apply-selection");
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Stage {
            buffer_id,
            version,
            sequence,
            request,
        },
    ] = requests.as_slice()
    else {
        panic!("expected a new stage request using the written Index baseline");
    };
    assert_eq!(
        (*buffer_id, &request.index),
        (pane.buffer_id, &written.index)
    );

    let replayed = git_worktree_snapshot(&state, &[&target.path], &[&target.path], &[]);
    let latest = git_worktree_snapshot(&state, &[&target.path], &[&target.path], &[]);
    assert!(workbench.pages.publish_git_worktree(latest).is_some());
    let obsolete = index_snapshot(&target.path, "obsolete", "older stage\n");
    workbench
        .apply_document(
            DocumentEvent::Staged {
                buffer_id: *buffer_id,
                sequence: *sequence,
                version: *version,
                index: obsolete.index,
                text: obsolete.text,
                git_worktree: Ok(git_stage_update(replayed, None)),
            },
            &state,
        )
        .unwrap();

    command(&mut workbench, &state, "diff.apply-selection");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { request, .. }] if request.index == written.index
    ));
}

#[test]
fn the_file_gutter_reuses_the_project_diff_after_switching_documents() {
    let state = SessionSnapshot {
        workspace_root: r"C:\repo".into(),
        buffers: [(7, r"C:\repo\nested\review.txt"), (8, r"C:\repo\other.txt")]
            .map(|(id, path)| zess_protocol::BufferSummary {
                id,
                kind: BufferKind::Text {
                    path: Some(path.into()),
                },
                modified: false,
                definition_supported: false,
                diagnostics: None,
            })
            .into(),
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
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
    let (subscription, generation) = open_git_sidebar(&mut workbench, &state);
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["nested/review.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &read, 7, "before\n", "after\n");
    project_frame_with_deletion(&mut workbench, &state, "before");
    command(&mut workbench, &state, "focus-right");
    command(&mut workbench, &state, "quit");

    let render_mark = |workbench: &mut Workbench| {
        let frame = workbench.render(&state, 100, 12).unwrap();
        let (_, row) = hit(&frame, "after");
        let column = u16::try_from(document_column(workbench, &frame))
            .expect("the editor area begins within the terminal width");
        assert_eq!(span_at(&frame, column, row).style, "diff.added.gutter");
        assert!(comparison_reads(workbench).is_empty());
    };
    render_mark(&mut workbench);

    command(&mut workbench, &state, "buffer-next");
    workbench.render(&state, 100, 12).unwrap();
    let [other] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(other.3.path, "other.txt");
    command(&mut workbench, &state, "buffer-previous");
    render_mark(&mut workbench);

    command(&mut workbench, &state, "vsplit");
    command(&mut workbench, &state, "buffer-next");
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    assert_eq!(workbench.panes.as_ref().unwrap().panes().len(), 3);
    render_mark(&mut workbench);

    let baseline = GitComparison::Unstaged {
        target: other.3.clone(),
        baseline: index_snapshot(&other.3.path, "other", "old other\n"),
    };
    publish_comparison(&mut workbench, &state, &other, 8, baseline.clone());
    publish_git_update(
        &mut workbench,
        &state,
        other.0,
        other.1,
        ResourceUpdateKind::Page,
        vec![HostRequest::RefreshGitGutter],
        None,
    );
    let [active] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(active.3.path, "other.txt");
    publish_comparison(&mut workbench, &state, &active, 8, baseline);
    let [inactive] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(inactive.3.path, "nested/review.txt");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The reconnect carries one sidebar through a refresh and a newer selection so the test can check which request is replayed and which result is ignored."
)]
fn reconnecting_the_sidebar_replays_the_new_selection_and_ignores_the_previous_refresh() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    command(&mut workbench, &state, "git.sidebar");
    let (subscription, generation) = workbench
        .pages
        .take_requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Resource {
                request:
                    ResourceRequest::Subscribe {
                        subscription_id,
                        input,
                        source,
                        ..
                    },
            } if source.kind.as_str() == "git-sidebar" => Some((subscription_id, input.generation)),
            _ => None,
        })
        .unwrap();
    let action = |workbench: &mut Workbench, generation, request| {
        publish_git_update(
            workbench,
            &state,
            subscription,
            generation,
            ResourceUpdateKind::Page,
            vec![request],
            None,
        );
    };
    action(
        &mut workbench,
        generation,
        HostRequest::Action {
            name: "git.open-comparison".into(),
            argument: json!({ "side": "unstaged", "path": "a" }),
        },
    );
    let [initial] = comparison_reads(&workbench).try_into().unwrap();
    let first_comparison = || GitComparison::Unstaged {
        target: initial.3.clone(),
        baseline: index_snapshot("a", "a-index", "first file\n"),
    };
    publish_comparison(&mut workbench, &state, &initial, 8, first_comparison());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    command(&mut workbench, &state, "git.sidebar-focus");
    action(
        &mut workbench,
        initial.1,
        HostRequest::RefreshGitComparisons { paths: None },
    );
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(refresh.3, initial.3);
    action(
        &mut workbench,
        refresh.1,
        HostRequest::Action {
            name: "git.open-comparison".into(),
            argument: json!({ "side": "staged", "path": "b", "original_path": "b-old" }),
        },
    );
    let [selection] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(
        (selection.2, selection.3.path.as_str()),
        (DiffSide::Staged, "b")
    );
    action(
        &mut workbench,
        selection.1,
        HostRequest::RefreshGitComparisons { paths: None },
    );
    publish_comparison(&mut workbench, &state, &refresh, 9, first_comparison());
    assert!(comparison_reads(&workbench).is_empty());
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);

    workbench.split_pane(Axis::Vertical, &state).unwrap();
    let split = workbench.active_pane().unwrap();
    assert_ne!(split.view_id, 1);
    workbench.reconnect();
    let [replayed] = comparison_reads(&workbench).try_into().unwrap();
    assert_ne!(replayed.0, selection.0);
    assert_eq!((&replayed.2, &replayed.3), (&selection.2, &selection.3));
    let selected_comparison = || GitComparison::Staged {
        target: selection.3.clone(),
        baseline: "second file\n".into(),
        patch_revision: None,
        hunks: Vec::new(),
    };
    publish_comparison(
        &mut workbench,
        &state,
        &selection,
        10,
        selected_comparison(),
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    publish_comparison(&mut workbench, &state, &replayed, 11, selected_comparison());
    assert_eq!(workbench.active_pane(), Some(split));
    workbench.focus_pane(1);
    assert_eq!(
        workbench.active_pane().unwrap(),
        DocumentPane {
            view_id: 1,
            buffer_id: 11
        }
    );
    assert!(workbench.active_git_comparison());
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

#[test]
fn unstaging_moves_to_the_previous_hunk_and_stops_at_the_first_hunk() {
    let (mut workbench, state) = standalone_staged_comparison("new a\ncontext\nnew b\n");
    workbench.invalidate_git_sidebar_comparison(None);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        8,
        GitComparison::Staged {
            target: read.3.clone(),
            baseline: "old a\ncontext\nold b\n".into(),
            patch_revision: Some(7),
            hunks: vec![
                StagedHunk {
                    change: zess_git::LineChange {
                        original: 0..1,
                        modified: 0..1,
                    },
                    rows: PatchRow(3)..=PatchRow(4),
                },
                StagedHunk {
                    change: zess_git::LineChange {
                        original: 2..3,
                        modified: 2..3,
                    },
                    rows: PatchRow(6)..=PatchRow(7),
                },
            ],
        },
    );
    project_frame_with_deletion(&mut workbench, &state, "old a");
    command(&mut workbench, &state, HunkMotion::Last.id());
    for line in [2, 0] {
        let effects = command(&mut workbench, &state, "git-diff.unstage-hunk");
        let [
            Effect::Command(CommandAction::ApplyPagePatch {
                subscription_id,
                request,
            }),
        ] = effects.as_slice()
        else {
            panic!("expected a patch request")
        };
        assert_eq!(workbench.documents.position(8, 1).unwrap().0, line);
        workbench.advance_git_patch(*subscription_id, request.side);
        assert_eq!(workbench.documents.position(8, 1).unwrap().0, 0);
    }
}

#[test]
fn refreshing_an_unrelated_file_does_not_accept_an_invalidated_comparison() {
    let (mut workbench, state) = standalone_staged_comparison("initial contents\n");
    workbench.invalidate_git_sidebar_comparison(None);
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    workbench.invalidate_git_sidebar_comparison(Some(&["note.txt".into()]));
    workbench.invalidate_git_sidebar_comparison(Some(&["other.txt".into()]));

    publish_comparison(
        &mut workbench,
        &state,
        &refresh,
        9,
        GitComparison::Staged {
            target: refresh.3.clone(),
            baseline: "before\n".into(),
            patch_revision: None,
            hunks: Vec::new(),
        },
    );
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 8);
    let [replacement] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(replacement.3, refresh.3);
}

#[test]
fn refreshing_a_staged_comparison_restores_the_current_document_view() {
    let text = "first long line\nsecond long line\nthird long line\n";
    let (mut workbench, state) = standalone_staged_comparison(text);
    let pane = workbench.active_pane().unwrap();
    let position = zess_protocol::workspace_view::DocumentViewState {
        ranges: vec![zess_protocol::TextRange {
            anchor: 18,
            head: 27,
        }],
        primary: 0,
        mode: "select".into(),
        scroll: 1,
        horizontal_scroll: 4,
    };
    workbench
        .documents
        .restore_view(pane.buffer_id, pane.view_id, &position)
        .unwrap();

    workbench.invalidate_git_sidebar_comparison(None);
    let [refresh] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(&mut workbench, &state, &refresh, 9, "before\n", text);

    let pane = workbench.active_pane().unwrap();
    assert_eq!(pane.buffer_id, 9);
    assert_eq!(
        workbench.documents.view_state(pane.buffer_id, pane.view_id),
        Some(position)
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The stage receipt refers to the revision captured between two edits so the test can compare the staged content with the later live text."
)]
fn live_diff_stages_the_selected_document_version_before_later_edits() {
    let (mut workbench, state) = browser();
    let mut registry = Registry::<()>::default();
    for (scope, mode, keys, name) in [
        ("text", "normal", &["i"][..], "insert"),
        ("text", "insert", &["Esc"][..], "escape"),
        (
            "git-diff-editor",
            "normal",
            &["space", "a"][..],
            "diff.apply-selection",
        ),
    ] {
        registry.register_action(
            name,
            name,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding(scope, mode, keys, name);
    }
    workbench.set_catalog(registry.binding_catalog());
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n",
        "@@ -1 +1 @@\n-baseline\n+working\n",
    );
    publish_file(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", raw, None)]),
        false,
        "file:note.txt",
    );
    let requests = workbench.pages.take_requests();
    let [
        ClientMessage::Resource {
            request:
                ResourceRequest::Update {
                    subscription_id,
                    input,
                    event: ResourceEvent::OpenLiveDiff { path, line },
                },
        },
    ] = requests.as_slice()
    else {
        panic!("expected the selected worktree comparison to open");
    };
    assert_eq!((path.as_str(), *line), ("note.txt", 0));
    let index: zess_git::IndexIdentity = serde_json::from_value(json!({
        "index": "/repo/.git/index",
        "path": "note.txt",
        "entry": null,
    }))
    .unwrap();
    workbench
        .apply_resource(
            ResourceUpdate {
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                kind: zess_protocol::resource::ResourceUpdateKind::SourceNavigation,
                document_scoped: false,
                subscription_id: *subscription_id,
                generation: input.generation,
                metadata: None,
                document: Some(PageDocument {
                    buffer_id: 7,
                    line: 0,
                    fullscreen: false,
                    live_diff: Some(zess_git::IndexSnapshot {
                        index: index.clone(),
                        text: "baseline\n".into(),
                    }),
                }),
                patch_revision: None,
                output: PluginOutput::default(),
            },
            &state,
        )
        .unwrap();
    assert_eq!(
        workbench.documents.requests(),
        [DocumentRequest::Read { buffer_id: 7 }]
    );
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 7,
                version: 18,
                modified: false,
                readonly: false,
                language: None,
                path: Some("/repo/note.txt".into()),
                text: "working\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "selected file");
    assert!(hit(&frame, "baseline").0 < hit(&frame, "working").0);
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "baseline");
    assert!(workbench.active_document(&state).is_none());
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "working");
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 7);
    assert_eq!(workbench.pages.subscription(), Some(*subscription_id));
    assert!(workbench.workspace_view(&state).page_document.is_none());
    let layout = workbench.pages.identities().intern_scope("git-diff-layout");
    assert!(!workbench.key_context(&state).scopes.contains(&layout));
    for key in ["i", "X", "Esc", "space", "a", "i", "Y"] {
        assert!(workbench.key(key, &state, 100).unwrap().is_empty());
    }
    let requests = workbench.documents.requests();
    let [
        DocumentRequest::Edit {
            buffer_id: 7,
            sequence: 1,
            changes,
            ..
        },
    ] = requests.as_slice()
    else {
        panic!("expected the edit made before staging");
    };
    assert_eq!(changes[0].insert, "X");
    for sequence in [1, 2] {
        workbench
            .apply_document(
                DocumentEvent::Applied {
                    buffer_id: 7,
                    sequence,
                    version: 18 + sequence,
                    modified: true,
                },
                &state,
            )
            .unwrap();
        if sequence == 1 {
            assert!(matches!(
                workbench.documents.requests().as_slice(),
                [DocumentRequest::History {
                    buffer_id: 7,
                    sequence: 2,
                    ..
                }]
            ));
        }
    }
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, sequence: 3, version: 20, request }]
            if request.index == index && request.lines == std::slice::from_ref(&(0..=0))
    ));
    assert!(workbench.documents.requests().is_empty());
    assert!(workbench.documents.text(7).unwrap().text().contains('Y'));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while workbench
        .pages
        .live_editor()
        .unwrap()
        .optimistic_index()
        .is_none()
    {
        assert!(std::time::Instant::now() < deadline);
        workbench.poll_syntax();
        std::thread::yield_now();
    }
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert!(hit(&frame, "Xworking").0 < hit(&frame, "Y").0);
    let stage_base = git_worktree_snapshot(&state, &["note.txt"], &[], &["note.txt"]);
    assert!(
        workbench
            .pages
            .publish_git_worktree(stage_base.clone())
            .is_some()
    );
    let receipt = DocumentEvent::Staged {
        buffer_id: 7,
        sequence: 3,
        version: 20,
        index,
        text: "Xworking\n".into(),
        git_worktree: Ok(git_stage_update(
            git_worktree_snapshot(&state, &["note.txt"], &["note.txt"], &[]),
            Some(&stage_base),
        )),
    };
    workbench.apply_document(receipt.clone(), &state).unwrap();
    assert!(
        workbench
            .apply_document(receipt, &state)
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Edit { buffer_id: 7, sequence: 4, base_version: 20, changes, .. }]
            if changes[0].insert == "Y"
    ));
    assert_eq!(workbench.documents.modified(7), Some(true));
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert!(hit(&frame, "Xworking").0 < hit(&frame, "Y").0);
    hit(&frame, "Working Tree [+]");
}

#[test]
fn built_in_diff_yanks_source_text_with_ordinary_selections() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "--- /dev/null\n",
        "+++ b/note.txt\n",
        "@@ -0,0 +1,2 @@\n",
        "+\tlet café = 1;\n",
        "+next\n",
    );
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", raw, None)]),
        true,
    );

    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "café");
    for key in ["m", "i", "w", "y"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let mut document = workbench.documents.draft("");
    document.execute(1, TextCommand::PasteBefore).unwrap();
    assert_eq!(document.text(), "café");

    let (column, row) = hit(&frame, "let");
    workbench
        .mouse(
            &MouseEvent {
                kind: MouseKind::Press,
                column: column - 1,
                row,
            },
            &state,
            frame.width,
            frame.height,
        )
        .unwrap();
    for key in ["v", "l", "l", "l", "space"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let effects = workbench.key("y", &state, 100).unwrap();
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::ClipboardWrite { primary: false, text } if text == "\tlet"
    )));
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(4)..=PatchRow(4)]
    );

    let refreshed = raw.replace("+next", "+updated");
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", &refreshed, None)]),
        false,
    );
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(4)..=PatchRow(4)]
    );
}

#[test]
fn unified_project_diff_moves_through_removed_lines_and_preserves_the_target_column() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &read,
        7,
        "first\nearlier\nsecond\nthird\nshared line\nx\nremoved line\nlast",
        "first\nsecond\nthird\nshared line\nadded line\nlast",
    );
    let frame = project_frame_with_deletion_at_height(&mut workbench, &state, "removed line", 18);
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "shared line",
    );
    let pane = workbench.active_pane().unwrap();
    for _ in 0..3 {
        workbench.key("l", &state, 100).unwrap();
    }
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((3, 3)));
    for (key, baseline, position) in [
        ("j", true, (5, 1)),
        ("Down", true, (6, 3)),
        ("j", false, (4, 3)),
        ("k", true, (6, 3)),
        ("Up", true, (5, 1)),
        ("k", false, (3, 3)),
    ] {
        workbench.key(key, &state, 100).unwrap();
        let old = workbench.active_git_baseline();
        assert_eq!(old.is_some(), baseline, "{key} to {position:?}");
        let cursor = if let Some((text, _)) = old {
            text.view(BASELINE_VIEW).cursor()
        } else {
            workbench.documents.position(7, pane.view_id).unwrap()
        };
        assert_eq!(cursor, position);
    }
    command(&mut workbench, &state, "count-2");
    workbench.key("j", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor(), (6, 3));
    command(&mut workbench, &state, "git-diff.stage-hunk");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, request, .. }]
            if request.lines == std::slice::from_ref(&(4..=4))
    ));
}

#[test]
fn unified_project_diff_moves_across_the_line_break_between_removed_and_added_text() {
    let (mut workbench, state) = show_folded_project_diff();
    let pane = workbench.active_pane().unwrap();
    workbench.key("h", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor(), (0, "old opening".len()));
    workbench.key("l", &state, 100).unwrap();
    assert!(workbench.active_git_baseline().is_none());
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((0, 0)));
}

#[test]
fn unified_project_diff_keeps_selection_on_the_baseline_while_the_worktree_shrinks() {
    let (mut workbench, state) = show_folded_project_diff();
    let frame = workbench.render(&state, 100, 48).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "old closing",
    );
    workbench.key("v", &state, 100).unwrap();
    let pane = workbench.active_pane().unwrap();
    workbench
        .documents
        .edit(pane.buffer_id, pane.view_id, |text| {
            text.replace_line_range(pane.view_id, 1..text.line_count(), String::new())
        })
        .unwrap();

    workbench.key("k", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    let selection = &text.selections(BASELINE_VIEW)[0];
    assert_eq!((selection.anchor_row, selection.row), (19, 18));
}

#[test]
fn unified_project_diff_half_page_scroll_lands_on_the_visible_source() {
    let (mut workbench, state) = open_project_diff_for(&["note.txt"]);
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let baseline = format!("start\n{}end", numbered_lines("removed", 1..=10));
    publish_project_file(&mut workbench, &state, &read, 7, &baseline, "start\nend");
    project_frame_with_deletion(&mut workbench, &state, "removed 01");
    command(&mut workbench, &state, "focus-right");
    let pane = workbench.active_pane().unwrap();
    workbench.key("l", &state, 100).unwrap();

    command(&mut workbench, &state, "page-half-down");
    let (text, _) = workbench.active_git_baseline().unwrap();
    let height = workbench.editor_area(100, 12).height;
    assert_eq!(text.view(BASELINE_VIEW).cursor(), ((height - 1) / 2, 1));

    command(&mut workbench, &state, "page-half-up");
    assert!(workbench.active_git_baseline().is_none());
    assert_eq!(workbench.documents.position(7, pane.view_id), Some((0, 1)));
}

#[test]
fn unified_project_diff_visits_deletions_on_both_sides_of_a_file_boundary() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt", "beta.txt"]);
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    publish_comparison(
        &mut workbench,
        &state,
        &alpha,
        7,
        GitComparison::UnstagedDeletion {
            target: alpha.3.clone(),
            baseline: index_snapshot("alpha.txt", &"a".repeat(40), "removed first\nremoved end"),
        },
    );
    workbench.documents.requests();
    publish_project_snapshot(&mut workbench, &state, 7, alpha.2, "");
    project_frame_with_deletion(&mut workbench, &state, "removed end");
    let [beta] = comparison_reads(&workbench).try_into().unwrap();
    publish_project_file(
        &mut workbench,
        &state,
        &beta,
        8,
        "removed start\nnext",
        "next",
    );
    project_frame_with_deletion(&mut workbench, &state, "removed start");
    command(&mut workbench, &state, "focus-right");

    for (key, buffer, row) in [("j", 7, 1), ("j", 8, 0), ("k", 7, 1)] {
        workbench.key(key, &state, 100).unwrap();
        let (text, pane) = workbench.active_git_baseline().unwrap();
        assert_eq!(
            (pane.buffer_id, text.view(BASELINE_VIEW).cursor().0),
            (buffer, row)
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The same comparison is rendered split and unified, then exercised by row so styling, cursor, and commands can be checked against the visible source."
)]
fn unified_git_comparison_routes_removed_and_current_rows_to_their_source() {
    let pane = DocumentPane {
        view_id: 1,
        buffer_id: 7,
    };
    let state = SessionSnapshot {
        styles: diff_styles(),
        workspace_root: "/repo".into(),
        editor_options: zess_plugin::EditorOptions {
            mouse: true,
            ..Default::default()
        },
        buffers: vec![zess_protocol::BufferSummary {
            id: pane.buffer_id,
            kind: BufferKind::Text {
                path: Some("/repo/note.txt".into()),
            },
            modified: false,
            definition_supported: false,
            diagnostics: None,
        }],
        ..Default::default()
    };
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(pane.view_id, pane.buffer_id)),
        ..Default::default()
    };
    text_bindings(&mut workbench);
    command(&mut workbench, &state, "git.diff");
    let requests = comparison_reads(&workbench);
    let [request] = requests.as_slice() else {
        panic!("expected one Git comparison for the current file");
    };
    let (_, _, side, target, _) = request;
    assert_eq!(*side, DiffSide::Unstaged);
    assert_eq!(target.path, "note.txt");
    publish_comparison(
        &mut workbench,
        &state,
        request,
        pane.buffer_id,
        GitComparison::Unstaged {
            target: target.clone(),
            baseline: index_snapshot(
                "note.txt",
                &"a".repeat(40),
                "intro\n-before\ncontext\nremoved only\nlast\n",
            ),
        },
    );
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: pane.buffer_id,
                version: 1,
                modified: false,
                readonly: false,
                language: None,
                path: None,
                text: "intro\n+after\ncontext\nlast\n".into(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !workbench.poll_git_comparison() {
        assert!(
            std::time::Instant::now() < deadline,
            "Git comparison did not finish"
        );
        std::thread::yield_now();
    }
    let split = workbench.render(&state, 100, 18).unwrap();
    let (before_column, before_row) = hit(&split, "before");
    let (after_column, after_row) = hit(&split, "after");
    assert!(before_column < after_column);
    assert_eq!(before_row, after_row);
    assert_solid_diff_line(&split, "-before", after_column - 6, "diff.deleted");
    assert_solid_diff_line(&split, "+after", split.width, "diff.added");
    let (last_column, last_row) = hit(&split, "last");
    assert_eq!(last_column + 1, after_column);
    assert_eq!(span_at(&split, last_column - 2, last_row).style, "linenr");
    assert!(span_at(&split, last_column, last_row).style.is_empty());
    let narrow = workbench.render(&state, 18, 18).unwrap();
    assert_solid_diff_line(&narrow, "removed only", narrow.width, "diff.deleted");

    let mut effects = Vec::new();
    workbench
        .command(
            zess_plugin::CommandInvocation {
                name: "git.diff.layout.toggle".into(),
                argument: None,
            },
            &state,
            &mut effects,
        )
        .unwrap();
    assert!(effects.is_empty());
    let frame = workbench.render(&state, 100, 18).unwrap();
    let (before_column, before_row) = hit(&frame, "before");
    let (after_column, after_row) = hit(&frame, "after");
    assert_eq!(before_column, after_column);
    assert_eq!(before_row + 1, after_row);
    assert_eq!(hit(&frame, "context").1, after_row + 1);
    assert_eq!(hit(&frame, "removed only").1, after_row + 2);
    assert_eq!(hit(&frame, "last").1, after_row + 3);
    assert_solid_diff_line(&frame, "-before", frame.width, "diff.deleted");
    assert_solid_diff_line(&frame, "+after", frame.width, "diff.added");
    for key in ["space", "g", "s"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let split = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(hit(&split, "before").1, hit(&split, "after").1);
    command(&mut workbench, &state, "git.diff.layout.unified");
    let frame = workbench.render(&state, 100, 18).unwrap();
    command(&mut workbench, &state, "focus-left");
    let focused = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(focused.cursor.map(|(_, row)| row), Some(before_row));
    for (on_screen, key, copied) in [
        ("moved only", "s", "removed"),
        ("moved only", "l", "note.txt:4:3"),
        ("after", "l", "note.txt:2:2"),
        ("after", "p", "note.txt"),
    ] {
        mouse(&mut workbench, &state, &frame, MouseKind::Press, on_screen);
        assert!(workbench.key("ctrl-y", &state, 100).unwrap().is_empty());
        let effects = workbench.key(key, &state, 100).unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::ClipboardWrite { primary: false, text } if text == copied
        )));
    }
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "before");
    for key in ["v", "l", "l", "space"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let selected = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(
        span_at(&selected, before_column, before_row).style,
        "diff.deleted.selected"
    );
    assert!(
        workbench
            .key("y", &state, 100)
            .unwrap()
            .iter()
            .any(|effect| {
                matches!(effect, Effect::ClipboardWrite { primary: false, text } if text == "bef")
            })
    );
    assert!(matches!(
        command(&mut workbench, &state, "delete").as_slice(),
        [Effect::Notice(message)] if message == "buffer is read-only"
    ));
    assert!(
        workbench
            .native("diff.apply-selection", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    assert!(workbench.documents.requests().is_empty());
    assert_eq!(
        workbench.documents.text(pane.buffer_id).unwrap().text(),
        "intro\n+after\ncontext\nlast\n"
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "before");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "fter");
    command(&mut workbench, &state, "diff.apply-selection");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { request, .. }] if request.lines == std::slice::from_ref(&(1..=1))
    ));
    command(&mut workbench, &state, "focus-left");
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "context");
    command(&mut workbench, &state, "delete");
    assert_eq!(
        workbench.documents.text(pane.buffer_id).unwrap().text(),
        "intro\n+after\nontext\nlast\n"
    );
}

#[test]
fn project_diff_shows_an_unavailable_file_and_keeps_other_files_accessible() {
    let state = SessionSnapshot {
        styles: diff_styles(),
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
    publish_sidebar(
        &mut workbench,
        &state,
        subscription,
        generation,
        DiffSide::Unstaged,
        &["alpha.txt", "binary.dat"],
    );
    let [alpha] = comparison_reads(&workbench).try_into().unwrap();
    show_project_file(
        &mut workbench,
        &state,
        &alpha,
        7,
        "alpha base\n",
        "alpha edited\n",
    );
    let [binary] = comparison_reads(&workbench).try_into().unwrap();
    assert_eq!(binary.3.path, "binary.dat");

    let error = "Binary file";
    let effects = publish_comparison_outcome(
        &mut workbench,
        &state,
        &binary,
        GitComparisonOutcome::Unavailable(GitComparisonUnavailable::Binary),
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Notice(_)))
    );
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    let (column, row) = hit(&frame, error);
    assert_eq!(span_at(&frame, column, row).style, "error");
    assert!(
        span_at(&frame, column, row - 1)
            .text
            .starts_with("binary.dat")
    );

    mouse(&mut workbench, &state, &frame, MouseKind::Press, error);
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:binary.dat")
    );
    workbench.key("k", &state, 100).unwrap();
    assert_eq!(
        workbench.git.as_ref().unwrap().pages.primary_item(),
        Some("file:alpha.txt")
    );
    let frame = workbench.render(&state, 100, 12).unwrap();
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "alpha edited",
    );
    command(&mut workbench, &state, "diff.apply-selection");
    assert!(matches!(
        workbench.documents.requests().as_slice(),
        [DocumentRequest::Stage { buffer_id: 7, request, .. }] if request.lines == std::slice::from_ref(&(0..=0))
    ));
}

#[test]
fn selecting_text_in_a_formatted_preview_stages_only_the_selected_lines() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let rendered = concat!(
        "\x1b]1717;1;a;2;;note.txt\x07first formatted addition\n",
        "\x1b]1717;1;a;3;;note.txt\x07second formatted addition\n",
        "\x1b]1717;1;a;4;;note.txt\x07third formatted addition\n",
    );
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", REPLACEMENT, Some(rendered))]),
        true,
    );
    for key in ["v", "j", "space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(workbench.pages.mode(), Some(zess_plugin::ModeId::SELECT));
    let effects = workbench.key("a", &state, 100).unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::Command(CommandAction::ApplyPagePatch { request, .. })]
            if request.rows == [PatchRow(7)..=PatchRow(8)]
    ));
}

#[test]
fn staging_at_the_preview_cursor_requires_a_change_and_includes_its_whole_hunk() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", REPLACEMENT, None)]),
        true,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "context");
    assert_eq!(workbench.pages.preview_patch_scope(), None);
    for key in ["j", "j", "space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let effects = workbench.key("a", &state, 100).unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::Command(CommandAction::ApplyPagePatch { request, .. })]
            if request.rows == [PatchRow(6)..=PatchRow(9)]
    ));
}

#[test]
fn unstaging_a_preview_selection_moves_to_the_previous_hunk_after_success() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "--- a/note.txt\n+++ b/note.txt\n",
        "@@ -1 +1,4 @@\n+one\n context\n+two\n+three\n",
    );
    publish(
        &mut workbench,
        &state,
        PreviewContent::GitDiff {
            diff: GitDiff {
                source: DiffSource::Changes {
                    side: DiffSide::Staged,
                },
                files: vec![file("note.txt", raw, None)],
            },
        },
        true,
    );
    for key in ["j", "j", "v", "k", "space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let effects = workbench.key("u", &state, 100).unwrap();
    let [
        Effect::Command(CommandAction::ApplyPagePatch {
            subscription_id,
            request,
        }),
    ] = effects.as_slice()
    else {
        panic!("expected the selected staged lines to be unstaged");
    };
    assert_eq!(request.side, DiffSide::Staged);
    assert_eq!(request.rows, [PatchRow(5)..=PatchRow(6)]);
    assert_eq!(workbench.pages.mode(), Some(zess_plugin::ModeId::SELECT));
    workbench.advance_git_patch(*subscription_id, request.side);
    assert_eq!(workbench.pages.mode(), Some(zess_plugin::ModeId::NORMAL));
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["one"]);
}

#[test]
fn switching_a_delta_row_to_source_text_preserves_patch_identity() {
    let (mut workbench, state) = browser();
    text_bindings(&mut workbench);
    let rendered = concat!(
        "\x1b]1717;1;a;2;;note.txt\x07first formatted addition\n",
        "\x1b]1717;1;a;3;;note.txt\x07second formatted addition\n",
        "\x1b]1717;1;a;4;;note.txt\x07third formatted addition\n",
    );
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", REPLACEMENT, Some(rendered))]),
        true,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    command(&mut workbench, &state, "diff.toggle-selection");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "second formatted addition",
    );
    for key in ["space", "t"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(
        frame.cursor.map(|(_, row)| row),
        Some(hit(&frame, "second").1)
    );
    for key in ["m", "i", "w", "y"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let mut document = workbench.documents.draft("");
    document.execute(1, TextCommand::PasteBefore).unwrap();
    assert_eq!(document.text(), "second");
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(8)..=PatchRow(8)]
    );

    for key in ["space", "t"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["second formatted addition"]);
}

#[test]
fn clicking_a_change_in_the_source_preview_keeps_its_whole_block_selected() {
    let (mut workbench, state) = browser();
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", REPLACEMENT, None)]),
        false,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert!(selected(&frame).is_empty());
    assert_eq!(workbench.pages.scope(), Some("git"));

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        " third addition",
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(
        selected(&frame),
        ["before", "after   ␛", "second addition", "third addition"]
    );
    for (text, role) in [("before", "diff.deleted"), ("after   ␛", "diff.added")] {
        let (column, row) = hit(&frame, text);
        let gutter = assert_diff_gutter(&frame, column, row, role);
        assert_eq!(gutter.style, format!("{role}.gutter"));
        assert_eq!(span_at(&frame, column, row).style, role);
        assert_eq!(span_at(&frame, frame.width - 2, row).style, role);
    }
    assert!(frame.cursor.is_some());
    assert!(!frame.rows.iter().flat_map(|row| &row.spans).any(|span| {
        span.text.contains('\x1b')
            || span.text.contains("selected file") && span.style.starts_with("selection")
    }));
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(6)..=PatchRow(9)]
    );

    command(&mut workbench, &state, "preview.return");
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert!(selected(&frame).is_empty());
    assert!(frame.rows.iter().flat_map(|row| &row.spans).any(|span| {
        span.text.contains("selected file") && span.style.starts_with("selection")
    }));
    assert!(frame.cursor.is_none());
}

#[test]
fn dragging_diff_rows_selects_a_range_that_survives_refresh() {
    let (mut workbench, state) = browser();
    let content = |raw| git_diff(vec![file("note.txt", raw, None)]);
    publish(&mut workbench, &state, content(REPLACEMENT), true);
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, " after");
    publish(&mut workbench, &state, content(REPLACEMENT), false);
    let frame = workbench.render(&state, 100, 18).unwrap();
    for (kind, marker) in [
        (MouseKind::Drag, " second addition"),
        (MouseKind::Release, " second addition"),
        (MouseKind::Drag, " third addition"),
    ] {
        mouse(&mut workbench, &state, &frame, kind, marker);
    }
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["after   ␛", "second addition"]);

    let frame = workbench.render(&state, 100, 6).unwrap();
    let position = workbench.pages.snapshot().stack[0].preview.clone().unwrap();
    assert!(position.scroll > 0);

    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        " second addition",
    );
    let changed = REPLACEMENT.replace("+third addition", "+updated addition");
    publish(&mut workbench, &state, content(&changed), false);
    let frame = workbench.render(&state, 100, 6).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Drag, " before");
    let frame = workbench.render(&state, 100, 6).unwrap();
    assert_eq!(selected(&frame), ["second addition"]);
    assert_eq!(
        workbench.pages.snapshot().stack[0].preview.as_ref(),
        Some(&position)
    );
    assert!(frame.cursor.is_some());
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(8)..=PatchRow(8)]
    );
}

#[test]
fn clicking_a_scrolled_diff_with_a_range_selects_the_line_under_the_pointer() {
    let (mut workbench, state) = browser();
    let mut raw =
        String::from("diff --git a/new b/new\n--- /dev/null\n+++ b/new\n@@ -0,0 +1,30 @@\n");
    raw.extend((0..30).map(|line| format!("+line {line:02}\n")));
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("new", &raw, None)]),
        true,
    );
    command(&mut workbench, &state, "diff.range-selection");
    command(&mut workbench, &state, "diff.move-next");
    command(&mut workbench, &state, "preview.return");
    let frame = workbench.render(&state, 100, 10).unwrap();
    let (column, row) = hit(&frame, "Unstaged");
    let scroll = MouseEvent {
        kind: MouseKind::ScrollDown,
        column,
        row,
    };
    for _ in 0..4 {
        workbench
            .mouse(&scroll, &state, frame.width, frame.height)
            .unwrap();
    }
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git"));
    assert!(selected(&frame).is_empty());
    let clicked = hit(&frame, " line 12");
    mouse(&mut workbench, &state, &frame, MouseKind::Press, " line 12");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Release,
        " line 12",
    );

    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git-diff"));
    assert_eq!(hit(&frame, " line 12"), clicked);
    assert_eq!(selected(&frame), ["line 12"]);
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(16)..=PatchRow(16)]
    );
}

#[test]
fn clicking_patch_metadata_preserves_the_selected_source_line() {
    let (mut workbench, state) = browser();
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "index 1111111..2222222 100644\n",
        "--- a/note.txt\n",
        "+++ b/note.txt\n",
        "@@ -5,2 +8,2 @@\n",
        " context\n",
        "-before\n",
        "\\ No newline at end of file\n",
        "+after\n",
    );
    publish(
        &mut workbench,
        &state,
        PreviewContent::Diff { text: raw.into() },
        true,
    );
    command(&mut workbench, &state, "diff.toggle-selection");
    let frame = workbench.render(&state, 100, 18).unwrap();
    for marker in [
        "diff --git",
        "index 1111111",
        "--- a/note.txt",
        "+++ b/note.txt",
        "@@ -5,2 +8,2 @@",
        "No newline at end",
    ] {
        mouse(&mut workbench, &state, &frame, MouseKind::Press, marker);
        let frame = workbench.render(&state, 100, 18).unwrap();
        assert_eq!(selected(&frame), ["-before"], "{marker}");
    }

    command(&mut workbench, &state, "diff.range-selection");
    command(&mut workbench, &state, "diff.move-next");
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["-before", "+after"]);
    for (marker, expected) in [(" context", "8 "), ("-before", "6 "), ("+after", "9 ")] {
        let (_, row) = hit(&frame, marker);
        let numbers = frame.rows[usize::from(row)]
            .spans
            .iter()
            .filter(|span| span.style.starts_with("linenr"))
            .map(|span| span.text.trim_start())
            .collect::<Vec<_>>();
        assert_eq!(numbers, [expected]);
    }
    assert!(frame.cursor.is_none());
}

#[test]
fn a_mapped_change_selects_the_original_patch_rows_in_block_and_line_modes() {
    let (mut workbench, state) = browser();
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "index 1111111..2222222 100644\n",
        "--- a/note.txt\n",
        "+++ b/note.txt\n",
        "@@ -1,4 +1,4 @@\n",
        "-old-a1\n-old-a2\n+new-a1\n+new-a2\n context\n-old-b\n+new-b\n",
    );
    let rendered = concat!(
        "\x1b]1717;1;f;;;note.txt\x07note.txt for review\n",
        "\x1b]1717;1;d;1;1;note.txt\x07\x1b]1717;1;a;1;;note.txt\x07A first\n",
        "\x1b]1717;1;d;4;4;note.txt\x07\x1b]1717;1;a;4;;note.txt\x07B only\n",
        "\x1b]1717;1;d;1;2;note.txt\x07\x1b]1717;1;a;2;;note.txt\x07A second\n",
    );
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", raw, Some(rendered))]),
        false,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert!(selected(&frame).is_empty());
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "A second");
    for (next, expected) in [
        (None, vec!["A first", "A second"]),
        (Some("diff.move-next"), vec!["B only"]),
        (Some("diff.move-previous"), vec!["A first", "A second"]),
    ] {
        if let Some(next) = next {
            command(&mut workbench, &state, next);
        }
        let frame = workbench.render(&state, 100, 18).unwrap();
        assert_eq!(selected(&frame), expected);
        assert!(frame.cursor.is_none());
    }
    let request = patch(&mut workbench, &state);
    assert_eq!(request.target.path, "note.txt");
    assert_eq!(
        request.rows,
        [
            PatchRow(5)..=PatchRow(5),
            PatchRow(6)..=PatchRow(6),
            PatchRow(7)..=PatchRow(7),
            PatchRow(8)..=PatchRow(8),
        ]
    );

    command(&mut workbench, &state, "diff.toggle-selection");
    let frame = workbench.render(&state, 100, 18).unwrap();
    mouse(&mut workbench, &state, &frame, MouseKind::Press, "A second");
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["A second"]);
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(6)..=PatchRow(6), PatchRow(8)..=PatchRow(8)]
    );
}

#[test]
fn clicking_a_scrolled_external_preview_focuses_the_clicked_file() {
    let (mut workbench, state) = browser();
    let output = |label| {
        let mut text = String::new();
        for row in 0..8 {
            writeln!(text, "\x1b[31m{label} rendered {row:02}\x1b[0m").unwrap();
        }
        text
    };
    let first = output("first file");
    let second = output("second file");
    let first_raw = REPLACEMENT.replace("note.txt", "first.txt");
    let second_raw = REPLACEMENT
        .replace("note.txt", "second.txt")
        .replace("before", "second before");
    publish(
        &mut workbench,
        &state,
        git_diff(vec![
            file("first.txt", &first_raw, Some(&first)),
            file("second.txt", &second_raw, Some(&second)),
        ]),
        false,
    );
    let frame = workbench.render(&state, 100, 10).unwrap();
    let (column, row) = hit(&frame, "first file rendered 00");
    assert!(frame.rows[usize::from(row)].spans.iter().any(|span| {
        span.text.contains("first file rendered 00")
            && frame.styles[&span.style].foreground == Some(StyleColor::Indexed(1))
    }));
    for _ in 0..10 {
        workbench
            .mouse(
                &MouseEvent {
                    kind: MouseKind::ScrollDown,
                    column,
                    row,
                },
                &state,
                frame.width,
                frame.height,
            )
            .unwrap();
    }
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git"));
    assert!(selected(&frame).is_empty());
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "second file rendered 07",
    );
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git-diff"));
    assert!(selected(&frame).iter().any(|row| row == "-second before"));
    assert!(
        frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .all(|span| { !span.text.contains("file rendered") })
    );
    assert_eq!(patch(&mut workbench, &state).target.path, "second.txt");

    command(&mut workbench, &state, "diff.toggle-selection");
    command(&mut workbench, &state, "diff.move-next");
    command(&mut workbench, &state, "preview.return");
    let frame = workbench.render(&state, 100, 10).unwrap();
    hit(&frame, "second file rendered 00");
    assert!(selected(&frame).is_empty());
    command(&mut workbench, &state, "preview.focus");
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(selected(&frame), ["+after  ␛"]);
    let request = patch(&mut workbench, &state);
    assert_eq!(request.target.path, "second.txt");
    assert_eq!(request.rows, [PatchRow(7)..=PatchRow(7)]);
}

#[test]
fn project_diff_can_copy_and_stage_a_deleted_files_index_text() {
    let state = SessionSnapshot {
        styles: diff_styles(),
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
        &["deleted.txt"],
    );
    let [read] = comparison_reads(&workbench).try_into().unwrap();
    let baseline = index_snapshot("deleted.txt", &"a".repeat(40), "first line\nsecond line");
    publish_comparison(
        &mut workbench,
        &state,
        &read,
        8,
        GitComparison::UnstagedDeletion {
            target: read.3.clone(),
            baseline: baseline.clone(),
        },
    );
    workbench.documents.requests();
    workbench
        .apply_document(
            DocumentEvent::Snapshot(DocumentSnapshot {
                buffer_id: 8,
                version: 1,
                modified: false,
                readonly: true,
                language: None,
                path: None,
                text: String::new(),
                history: zess_protocol::document::DocumentHistory::default(),
            }),
            &state,
        )
        .unwrap();
    let frame = project_frame_with_deletion(&mut workbench, &state, "first line");
    assert!(hit(&frame, "first line").1 < hit(&frame, "second line").1);
    command(&mut workbench, &state, "focus-right");
    assert!(workbench.active_git_baseline().unwrap().0.readonly());

    workbench.key("j", &state, 100).unwrap();
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor().0, 1);
    for key in HunkMotion::First.keys() {
        workbench.key(key, &state, 100).unwrap();
    }
    let (text, _) = workbench.active_git_baseline().unwrap();
    assert_eq!(text.view(BASELINE_VIEW).cursor().0, 0);
    for key in ["j", "v", "l", "l", "space"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(
        workbench
            .key("y", &state, 100)
            .unwrap()
            .iter()
            .any(|effect| {
                matches!(effect, Effect::ClipboardWrite { text, .. } if text == "sec")
            })
    );
    assert!(
        workbench
            .native("diff.apply-selection", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    command(&mut workbench, &state, "select-all");
    for key in ["space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(
        matches!(workbench.key("a", &state, 100).unwrap().as_slice(),
        [Effect::Command(CommandAction::StageWorktreeDeletion { subscription_id, path, index })]
        if *subscription_id == subscription && path == "deleted.txt" && *index == baseline.index)
    );
    assert_eq!(workbench.documents.text(8).unwrap().text(), "");
}

#[test]
fn a_mapped_range_with_an_unresolved_row_cannot_be_staged() {
    let (mut workbench, state) = browser();
    let rendered = concat!(
        "\x1b]1717;1;d;2;2;note.txt\x07\x1b]1717;1;a;2;;note.txt\x07replacement\n",
        "\x1b]1717;1;a;99;;note.txt\x07unresolved\n",
        "\x1b]1717;1;a;3;;note.txt\x07second addition\n",
    );
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", REPLACEMENT, Some(rendered))]),
        true,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    command(&mut workbench, &state, "diff.toggle-selection");
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(6)..=PatchRow(6), PatchRow(7)..=PatchRow(7)]
    );
    for (kind, marker) in [
        (MouseKind::Press, "replacement"),
        (MouseKind::Drag, "second addition"),
        (MouseKind::Release, "second addition"),
    ] {
        mouse(&mut workbench, &state, &frame, kind, marker);
    }
    let effects = command(&mut workbench, &state, "diff.apply-selection");
    assert!(matches!(
        effects.as_slice(),
        [Effect::Error(error)] if error.message == "selected row has no reliable original patch mapping"
    ));
}

#[test]
fn mapped_file_headers_preserve_selection_and_source_navigation_uses_the_clicked_file() {
    let (mut workbench, state) = browser();
    let make_file = |name: &str| {
        let path = format!("dir/{name}.txt");
        let raw = format!(
            "diff --git a/{path} b/{path}\nindex 1111111..2222222 100644\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+new\n"
        );
        let rendered = format!(
            "\x1b]1717;1;d;1;1;{path}\x07{name} old\n\x1b]1717;1;a;1;;{path}\x07{name} new\n"
        );
        let mut file = file(&path, &raw, Some(&rendered));
        file.rendered.as_mut().unwrap().file_header = true;
        file
    };
    publish(
        &mut workbench,
        &state,
        git_diff(vec![make_file("first"), make_file("second")]),
        false,
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "dir/first.txt");
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "dir/second.txt",
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["first old", "first new"]);
    mouse(
        &mut workbench,
        &state,
        &frame,
        MouseKind::Press,
        "second new",
    );
    let frame = workbench.render(&state, 100, 18).unwrap();
    assert_eq!(selected(&frame), ["second old", "second new"]);
    let request = patch(&mut workbench, &state);
    assert_eq!(request.target.path, "dir/second.txt");
    assert_eq!(
        request.rows,
        [PatchRow(5)..=PatchRow(5), PatchRow(6)..=PatchRow(6)]
    );
    workbench.pages.take_requests();
    command(&mut workbench, &state, "diff.edit-source");
    assert!(matches!(
        workbench.pages.take_requests().as_slice(),
        [ClientMessage::Resource {
            request: ResourceRequest::Update {
                event: ResourceEvent::OpenSource {path, line: 0, fullscreen: true},
                ..
            }
        }] if path == "dir/second.txt"
    ));
}

#[test]
fn raw_diff_starts_at_the_hunk_when_patch_headers_do_not_fit() {
    for (lines, height, first_visible) in [
        (2, 18, "diff --git a/note.txt b/note.txt"),
        (40, 8, "@@ -0,0 +1,40 @@"),
    ] {
        let (mut workbench, state) = browser();
        let mut raw = format!(
            "diff --git a/note.txt b/note.txt\nindex 1111111..2222222 100644\n--- a/note.txt\n+++ b/note.txt\n@@ -0,0 +1,{lines} @@\n"
        );
        raw.extend((0..lines).map(|line| format!("+line {line}\n")));
        publish(
            &mut workbench,
            &state,
            PreviewContent::Diff { text: raw },
            true,
        );
        let frame = workbench.render(&state, 100, height).unwrap();
        let (_, header) = hit(&frame, "Unstaged");
        assert_eq!(hit(&frame, first_visible).1, header + 1);
        assert!(selected(&frame).iter().any(|row| row == "+line 0"));
    }
}

#[test]
fn a_binary_diff_has_no_text_selection_or_source_jump() {
    let (mut workbench, state) = browser();
    publish(
        &mut workbench,
        &state,
        PreviewContent::Diff {
            text: "diff --git a/f b/f\nBinary files a/f and b/f differ\n".into(),
        },
        true,
    );
    for name in [
        "diff.range-selection",
        "diff.move-next",
        "diff.move-previous",
        "diff.goto-first",
        "diff.goto-last",
    ] {
        command(&mut workbench, &state, name);
    }
    let frame = workbench.render(&state, 100, 18).unwrap();
    hit(&frame, "Binary files a/f and b/f differ");
    assert!(frame.cursor.is_none());
    assert!(selected(&frame).is_empty());
    workbench.pages.take_requests();
    let effects = command(&mut workbench, &state, "diff.edit-source");
    assert!(matches!(
        effects.as_slice(),
        [Effect::Error(error)] if error.message == "this diff has no selected source line"
    ));
    assert!(workbench.pages.take_requests().is_empty());
}

#[test]
fn diff_search_marks_the_matching_row_within_a_selected_change_block() {
    let (mut workbench, state) = browser();
    let mut registry = Registry::<()>::default();
    for (scope, mode, key, command) in [
        ("diff", "normal", "/", "diff.search-forward"),
        ("diff", "normal", "?", "diff.search-backward"),
        ("diff", "normal", "n", "diff.search-next"),
        ("diff", "normal", "N", "diff.search-previous"),
        ("global", "prompt", "Enter", "prompt.submit"),
        ("global", "prompt", "Esc", "prompt.cancel"),
    ] {
        registry.register_action(
            command,
            command,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry
            .keymap
            .map(scope, mode, vec![key.into()], Some(command.into()));
    }
    workbench.set_catalog(registry.binding_catalog());
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file(
            "note.txt",
            REPLACEMENT,
            Some("formatted diff without row metadata\n"),
        )]),
        true,
    );

    let match_line = |workbench: &mut Workbench| {
        let frame = workbench.render(&state, 100, 18).unwrap();
        let selected = selected(&frame);
        let line = frame
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .find(|span| span.style == "selection.match")
            .map(|span| {
                let line = span.text.trim_end();
                assert!(selected.iter().any(|selected| selected == line));
                line.to_owned()
            });
        (line, frame.prompt)
    };
    assert_eq!(match_line(&mut workbench), (None, String::new()));
    let block = patch(&mut workbench, &state).rows;

    for key in ["/", "a", "d", "d", "i", "t", "i", "o", "n"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(
        match_line(&mut workbench),
        (Some("+second addition".into()), "search:addition".into())
    );
    for key in ["Enter", "n"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(
        match_line(&mut workbench),
        (Some("+third addition".into()), String::new())
    );
    workbench.key("N", &state, 100).unwrap();
    assert_eq!(
        match_line(&mut workbench),
        (Some("+second addition".into()), String::new())
    );
    assert_eq!(patch(&mut workbench, &state).rows, block);

    for key in ["?", "a", "d", "d", "i", "t", "i", "o", "n"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert_eq!(
        match_line(&mut workbench),
        (
            Some("+third addition".into()),
            "reverse search:addition".into()
        )
    );
    workbench.key("Esc", &state, 100).unwrap();
    assert_eq!(
        match_line(&mut workbench),
        (Some("+second addition".into()), String::new())
    );
}

#[test]
fn changing_a_mapped_diff_cancels_search_and_retains_the_presearch_selection() {
    let (mut workbench, state) = browser();
    workbench.set_catalog(zess_plugin::BindingCatalog::default());
    let compact = concat!(
        "\x1b]1717;1;d;2;2;note.txt\x07\x1b]1717;1;a;2;;note.txt\x07replacement\n",
        "\x1b]1717;1;a;3;;note.txt\x07second addition\n",
        "\x1b]1717;1;a;4;;note.txt\x07third addition\n",
    );
    let decorated = format!("{}{compact}", "decoration\n".repeat(16));
    let preview = |output| git_diff(vec![file("note.txt", REPLACEMENT, Some(output))]);
    publish(&mut workbench, &state, preview(&decorated), true);
    command(&mut workbench, &state, "diff.toggle-selection");
    command(&mut workbench, &state, "diff.goto-last");
    let frame = workbench.render(&state, 100, 12).unwrap();
    assert_eq!(selected(&frame), ["third addition"]);

    command(&mut workbench, &state, "diff.search-forward");
    workbench.paste("replacement", &state).unwrap();
    let frame = workbench.render(&state, 100, 13).unwrap();
    assert_eq!(frame.prompt, "search:replacement");
    assert_eq!(selected(&frame), ["replacement"]);
    publish(&mut workbench, &state, preview(&decorated), false);
    let frame = workbench.render(&state, 100, 13).unwrap();
    assert!(frame.prompt.contains("replacement"));
    assert_eq!(selected(&frame), ["replacement"]);

    workbench.render(&state, 110, 13).unwrap();
    publish(&mut workbench, &state, preview(compact), false);
    let frame = workbench.render(&state, 110, 13).unwrap();
    assert!(frame.prompt.is_empty());
    assert_eq!(selected(&frame), ["third addition"]);
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(9)..=PatchRow(9)]
    );
}

#[test]
fn focusing_a_scrolled_mapped_preview_selects_the_visible_change_block() {
    let (mut workbench, state) = browser();
    let raw = concat!(
        "diff --git a/note.txt b/note.txt\n",
        "--- a/note.txt\n",
        "+++ b/note.txt\n",
        "@@ -1,3 +1,3 @@\n",
        "-old-a\n+new-a\n context\n-old-b\n+new-b\n",
    );
    let rendered = format!(
        "\x1b]1717;1;d;1;1;note.txt\x07\x1b]1717;1;a;1;;note.txt\x07first change\n{}\x1b]1717;1;d;3;3;note.txt\x07\x1b]1717;1;a;3;;note.txt\x07second change\n",
        "decoration\n".repeat(20),
    );
    publish(
        &mut workbench,
        &state,
        git_diff(vec![file("note.txt", raw, Some(&rendered))]),
        false,
    );
    let frame = workbench.render(&state, 100, 10).unwrap();
    for _ in 0..10 {
        mouse(
            &mut workbench,
            &state,
            &frame,
            MouseKind::ScrollDown,
            "first change",
        );
    }
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(workbench.pages.scope(), Some("git"));
    assert!(selected(&frame).is_empty());
    let position = hit(&frame, "second change");

    command(&mut workbench, &state, "preview.focus");
    let frame = workbench.render(&state, 100, 10).unwrap();
    assert_eq!(hit(&frame, "second change"), position);
    assert_eq!(selected(&frame), ["second change"]);
    assert_eq!(
        patch(&mut workbench, &state).rows,
        [PatchRow(7)..=PatchRow(7), PatchRow(8)..=PatchRow(8)]
    );
}

#[test]
fn project_diff_keeps_the_predicted_hunk_until_git_confirms_or_rejects_it() {
    for succeeds in [false, true] {
        let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
        let [read] = comparison_reads(&workbench).try_into().unwrap();
        publish_project_file(
            &mut workbench,
            &state,
            &read,
            7,
            "first\ncontext\nsecond\n",
            "new first\ncontext\nnew second\n",
        );
        let frame = project_frame_with_deletion(&mut workbench, &state, "first");
        let positions =
            |frame: &Frame| ["new first", "context", "new second"].map(|line| hit(frame, line));
        let original = positions(&frame);
        let has_marker = |frame: &Frame, line: &str, style: &str| {
            let row = hit(frame, line).1;
            frame.rows[usize::from(row)]
                .spans
                .iter()
                .any(|span| span.style == style)
        };
        assert!(has_marker(&frame, "new first", "added.marker"));
        assert!(has_marker(&frame, "new second", "added.marker"));
        command(&mut workbench, &state, "git-sidebar.focus-editor");
        command(&mut workbench, &state, "git-diff.stage-hunk");
        let [
            DocumentRequest::Stage {
                buffer_id,
                sequence,
                version,
                ..
            },
        ] = workbench.documents.requests()[..]
        else {
            panic!("the selected hunk should produce one stage request");
        };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            workbench.poll_syntax();
            let frame = workbench.render(&state, 100, 12).unwrap();
            assert_eq!(positions(&frame), original);
            assert!(has_marker(&frame, "new second", "added.marker"));
            if has_marker(&frame, "new first", "added.marker.staged") {
                break;
            }
            assert!(has_marker(&frame, "new first", "added.marker"));
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let mut effects = Vec::new();
        assert!(
            workbench
                .native("git-diff.unstage-hunk", Value::Null, &state, &mut effects)
                .is_err()
        );
        assert!(effects.is_empty());

        let receipt = if succeeds {
            let written = index_snapshot("alpha.txt", "written", "new first\ncontext\nsecond\n");
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                index: written.index,
                text: written.text,
                git_worktree: Ok(git_stage_update(
                    git_worktree_snapshot(&state, &["alpha.txt"], &["alpha.txt"], &["alpha.txt"]),
                    None,
                )),
            }
        } else {
            DocumentEvent::Failed {
                buffer_id,
                sequence,
                error: zess_error::ErrorReport::message("index changed"),
            }
        };
        workbench.apply_document(receipt, &state).unwrap();
        workbench.poll_syntax();
        assert_eq!(
            workbench.documents.position(7, 1).unwrap().0,
            if succeeds { 2 } else { 0 }
        );
        let frame = workbench.render(&state, 100, 12).unwrap();
        assert_eq!(positions(&frame), original);
        let marker = if succeeds {
            "added.marker.staged"
        } else {
            "added.marker"
        };
        assert!(has_marker(&frame, "new first", marker));
        assert!(has_marker(&frame, "new second", "added.marker"));
    }
}
