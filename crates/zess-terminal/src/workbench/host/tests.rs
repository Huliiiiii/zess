use super::*;
use zess_protocol::{ViewArea, ViewContent, ViewSnapshot};

fn review() -> SessionSnapshot {
    let view = ViewSnapshot {
        view_id: 4,
        buffer_id: 7,
        kind: "review".into(),
        key_scopes: vec!["global".into(), "data".into(), "review".into()],
        command_buffer_kind: Some("review".into()),
        title: "Review".into(),
        header: "Review queue".into(),
        tabs: vec![],
        loading: false,
        column_alignment: ColumnAlignment::default(),
        right_inset: 0,
        version: None,
        mode: "normal".into(),
        text_metrics: None,
        statusline: None,
        options: Some(serde_json::json!({"statusline":""})),
        content: ViewContent::Items {
            rows: vec![SemanticRow {
                line_number: None,
                id: "doc".into(),
                text: "Chapter".into(),
                matches: Vec::new(),
                highlight: None,
                prefix: Vec::new(),
                cells: vec![vec![span("draft".into(), "comment")]],
                style: "item".into(),
                depth: 1,
            }],
        },
        scroll: 0,
        horizontal_scroll: 0,
        selection: ViewSelection::Items {
            ids: vec!["doc".into()],
            primary: Some("doc".into()),
        },
    };
    SessionSnapshot {
        focused_view: Some(4),
        views: vec![view],
        layout: vec![ViewArea {
            view_id: Some(4),
            buffer_id: 7,
            page_id: None,
            slot_id: None,
            x: 0,
            y: 0,
            width: 28,
            height: 4,
        }],
        ..Default::default()
    }
}

#[test]
fn a_plugin_view_projects_the_selected_item_and_its_columns_at_the_terminal_width() {
    let state = review();
    let wide = render(
        &state,
        28,
        5,
        None,
        &mut Statuslines::default(),
        state.styles.clone(),
    )
    .unwrap();
    assert_eq!(wide.rows[0].spans[0].text.trim_end(), "Review queue");
    assert_eq!(wide.rows[1].spans[0].text, "  Chapter");
    assert_eq!(wide.rows[1].spans[0].style, "selection.item");
    assert!(
        wide.rows[1]
            .spans
            .iter()
            .any(|s| s.style == "selection.comment" && s.text == "draft")
    );
    let narrow = render(
        &state,
        8,
        3,
        None,
        &mut Statuslines::default(),
        state.styles.clone(),
    )
    .unwrap();
    let visible = narrow.rows[1]
        .spans
        .iter()
        .map(|s| s.text.as_str())
        .collect::<String>();
    assert_eq!(visible, "  Chapte");
}

#[test]
fn a_selected_plugin_item_keeps_its_match_highlight() {
    let mut state = review();
    let ViewContent::Items { rows } = &mut state.views[0].content else {
        unreachable!()
    };
    rows[0].matches = std::iter::once(1..4).collect();
    let frame = render(
        &state,
        28,
        5,
        None,
        &mut Statuslines::default(),
        state.styles.clone(),
    )
    .unwrap();
    assert!(frame.rows[1].spans.iter().any(|span| {
        span.text == "hap"
            && span.style == "ui.match"
            && span.base_style.as_deref() == Some("selection.item")
    }));
}

#[test]
fn scrolled_diff_selections_stay_within_their_split() {
    let mut state = review();
    let view = &mut state.views[0];
    view.kind = "diff".into();
    view.header.clear();
    let ViewContent::Items { rows } = &mut view.content else {
        unreachable!();
    };
    rows[0].cells = vec![vec![span("abcdefg".into(), "diff.added")]];
    let mut right = view.clone();
    right.view_id = 5;
    right.horizontal_scroll = 2;
    state.views.push(right);
    state.focused_view = Some(5);

    let left_area = &mut state.layout[0];
    left_area.width = 7;
    let mut right_area = left_area.clone();
    right_area.view_id = Some(5);
    right_area.x = 8;
    state.layout.push(right_area);

    let frame = render(
        &state,
        15,
        5,
        None,
        &mut Statuslines::default(),
        state.styles.clone(),
    )
    .unwrap();
    let row = &frame.rows[0].spans;
    assert_eq!(
        row.iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        " abcde │▏cdefg▕"
    );
    assert_eq!(&row[row.len() - 2], &span("cdefg".into(), "diff.added"));
    let narrow = render(
        &state,
        1,
        5,
        None,
        &mut Statuslines::default(),
        state.styles.clone(),
    )
    .unwrap();
    assert_eq!(narrow.rows[0].spans, [span("c".into(), "diff.added")]);
}

#[test]
fn a_layout_cannot_display_a_view_whose_buffer_has_been_replaced() {
    let mut state = review();
    state.layout[0].buffer_id = 8;
    assert!(
        render(
            &state,
            28,
            5,
            None,
            &mut Statuslines::default(),
            state.styles.clone()
        )
        .is_err()
    );
}

#[test]
fn a_session_confirmation_uses_its_own_keys_and_targets_the_prompt_owner() {
    use crate::workbench::{Effect, Workbench, tests::confirmation_registry};

    let mut state = review();
    state.views[0].key_scopes = vec!["confirmation".into()];
    state.prompt = Some(zess_protocol::PromptSnapshot {
        label: "Discard changes?".into(),
        error: None,
        owner_buffer: 7,
        kind: "discard".into(),
        text: String::new(),
        cursor: 0,
        owner_view: 4,
    });
    let mut workbench = Workbench::default();
    workbench.set_catalog(confirmation_registry("v").binding_catalog());
    let frame = workbench.render(&state, 80, 12).unwrap();
    assert_eq!(frame.status, "Discard changes?  [v] Confirm  [Esc] Cancel");
    assert!(frame.cursor.is_none());
    assert!(workbench.key("Enter", &state, 80).unwrap().is_empty());
    assert!(workbench.key("y", &state, 80).unwrap().is_empty());
    assert!(workbench.paste("v", &state).unwrap().is_empty());
    assert!(workbench.key("n", &state, 80).unwrap().is_empty());
    for (key, expected) in [("v", "prompt.submit"), ("Esc", "prompt.cancel")] {
        assert!(matches!(
            workbench.key(key, &state, 80).unwrap().as_slice(),
            [Effect::Command(CommandAction::Request {
                target: CommandTarget::View { view_id: 4, buffer_id: 7 },
                request: HostRequest::Action { name, .. },
            })] if name == expected
        ));
    }
}

#[test]
fn a_prompt_cursor_must_address_a_character_boundary_in_its_owners_input() {
    let mut state = review();
    state.prompt = Some(zess_protocol::PromptSnapshot {
        label: "query: ".into(),
        error: None,
        owner_buffer: 7,
        kind: "query".into(),
        text: "λ".into(),
        cursor: 1,
        owner_view: 4,
    });
    assert!(state.validate().is_err());
    state.prompt.as_mut().unwrap().cursor = 2;
    assert!(state.validate().is_ok());
    for (width, height) in [(0, 0), (0, 1), (1, 0), (1, 1), (2, 2), (80, 24)] {
        let frame = render(
            &state,
            width,
            height,
            None,
            &mut Statuslines::default(),
            state.styles.clone(),
        )
        .unwrap();
        assert_eq!(frame.rows.len(), usize::from(height.saturating_sub(1)));
    }
    state.prompt.as_mut().unwrap().owner_buffer = 8;
    assert!(state.validate().is_err());
}

#[test]
fn a_surface_uses_the_loading_format_after_the_display_delay() {
    use std::time::{Duration, Instant};

    let mut state = SessionSnapshot::default();
    state.layout.push(ViewArea {
        view_id: None,
        page_id: Some(1),
        slot_id: Some("preview".into()),
        buffer_id: 2,
        x: 0,
        y: 0,
        width: 28,
        height: 4,
    });
    state.surfaces.push(SurfaceSnapshot {
        text_metrics: None,
        column_alignment: ColumnAlignment::default(),
        soft_wrap: false,
        page_id: 1,
        slot_id: "preview".into(),
        buffer_id: 2,
        header: "Preview".into(),
        loading: true,
        content: ViewContent::Items { rows: Vec::new() },
        scroll: 0,
        horizontal_scroll: 0,
    });
    let mut config = StatusConfig::default();
    config
        .status_formats
        .insert("loading".into(), " pending".into());
    let now = Instant::now();
    let mut statuslines = Statuslines::default();
    let mut heading = |at, config| {
        statuslines.begin_frame(at);
        let frame = render(
            &state,
            28,
            5,
            Some(config),
            &mut statuslines,
            state.styles.clone(),
        )
        .unwrap();
        statuslines.finish_frame();
        frame.rows[0].spans[0].text.trim_end().to_owned()
    };
    assert_eq!(heading(now, &config), "Preview");
    let ready = now + Duration::from_millis(200);
    assert_eq!(heading(ready, &config), "Preview pending");
    let mut hidden = config.clone();
    hidden
        .status_formats
        .insert("loading".into(), String::new());
    assert_eq!(heading(ready, &hidden), "Preview");
}

#[test]
fn a_text_surface_declares_the_metrics_for_its_source_fragments() {
    let mut state = review();
    state.surfaces.push(SurfaceSnapshot {
        text_metrics: None,
        column_alignment: ColumnAlignment::default(),
        soft_wrap: true,
        page_id: 1,
        slot_id: "preview".into(),
        buffer_id: 2,
        header: String::new(),
        loading: false,
        content: ViewContent::Text {
            lines: vec![zess_protocol::VisibleTextLine {
                line: 3,
                first_char: 12,
                first_column: 0,
                text: "source".into(),
                highlights: vec![],
                end_of_line: true,
            }],
        },
        scroll: 3,
        horizontal_scroll: 0,
    });
    assert!(state.validate().is_err());
    let surface = &mut state.surfaces[0];
    surface.text_metrics = Some(zess_protocol::TextMetrics {
        line_count: 3,
        cursor_line: None,
        tab_width: 4,
    });
    assert!(state.validate().is_err());
    state.surfaces[0].text_metrics.as_mut().unwrap().line_count = 4;
    assert!(state.validate().is_ok());
    state.surfaces[0].text_metrics.as_mut().unwrap().tab_width = 0;
    assert!(state.validate().is_err());
}
