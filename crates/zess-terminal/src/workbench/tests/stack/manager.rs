use super::*;
use zess_plugin::{StatusContent, StatusLine};
use zess_protocol::ClientMessage;

#[test]
fn explicit_ranges_select_rows_outside_the_outermost_selected_layers() {
    let (mut workbench, state) = documents(&[7, 8, 9, 10, 11]);
    native(&mut workbench, &state, "stack.open-manager");
    let layers = ids(&workbench, 1);
    for (range, expected) in [
        ("before-selection", vec![layers[5], layers[4]]),
        ("after-selection", vec![layers[0]]),
    ] {
        let (manager, _) = workbench.stack.manager_rows(1).unwrap();
        manager.select(&[layers[1], layers[3]]);
        workbench
            .native(
                "data.select",
                json!({"argument": range}),
                &state,
                &mut Vec::new(),
            )
            .unwrap();
        let selection = &workbench.active_manager().unwrap().position.selection;
        assert_eq!(
            selection.selected,
            expected.iter().map(u64::to_string).collect::<Vec<_>>()
        );
        assert_eq!(selection.primary, Some(expected[0].to_string()));

        let position = workbench.active_manager().unwrap().position.clone();
        workbench
            .native(
                "data.select",
                json!({"argument": range}),
                &state,
                &mut Vec::new(),
            )
            .unwrap();
        assert_eq!(workbench.active_manager().unwrap().position, position);
    }
}

#[test]
fn a_temporary_yank_preserves_the_selection_and_an_empty_selection_pastes_at_the_top() {
    let (mut workbench, state) = documents(&[7, 8, 9]);
    native(&mut workbench, &state, "stack.open-manager");
    native(&mut workbench, &state, "data.move-down");
    let position = workbench.active_manager().unwrap().position.clone();
    workbench
        .native(
            "yank",
            json!({"argument": "after-selection"}),
            &state,
            &mut Vec::new(),
        )
        .unwrap();
    assert_eq!(workbench.active_manager().unwrap().position, position);

    let (manager, _) = workbench.stack.manager_rows(1).unwrap();
    manager.select(&[]);
    native(&mut workbench, &state, "paste-after");
    assert_eq!(buffers(&workbench, 1), [7, 8, 9, 7, 8]);
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 8);
}

#[test]
fn invalid_delete_ranges_leave_the_stack_intact() {
    let (mut workbench, state) = documents(&[7, 8]);
    native(&mut workbench, &state, "stack.open-manager");
    native(&mut workbench, &state, "data.move-down");
    let original = workbench.workspace_view(&state);
    for argument in [json!("typo"), json!(42)] {
        assert!(
            workbench
                .native(
                    "delete",
                    json!({"argument": argument}),
                    &state,
                    &mut Vec::new()
                )
                .is_err()
        );
        assert_eq!(workbench.workspace_view(&state).stacks, original.stacks);
    }
}

#[test]
fn the_manager_rejects_refresh_and_leaves_unknown_commands_to_the_host() {
    let (mut workbench, state) = documents(&[7]);
    native(&mut workbench, &state, "stack.open-manager");
    assert!(
        workbench
            .native("data.refresh", Value::Null, &state, &mut Vec::new())
            .is_err()
    );
    assert!(
        !workbench
            .stack_command("data.custom", None, &state, &mut Vec::new())
            .unwrap()
    );
}

#[test]
fn a_script_statusline_receives_the_manager_selection_and_renders_its_result() {
    let (mut workbench, state) = documents(&[7, 8]);
    let mut catalog = BindingCatalog::default();
    catalog
        .status
        .view_options
        .insert("stack-manager".into(), json!({"statusline": "custom"}));
    workbench.set_catalog(catalog);
    native(&mut workbench, &state, "stack.open-manager");
    native(&mut workbench, &state, "data.extend-lines");
    workbench.render(&state, 32, 8).unwrap();
    let requests = workbench.statuslines.requests();
    let [ClientMessage::FormatStatusline { id, name, context }] = requests.as_slice() else {
        panic!("the manager should request its configured script statusline");
    };
    assert_eq!(name, "custom");
    assert_eq!(context.kind, "stack-manager");
    assert_eq!(
        context.content,
        StatusContent::Items {
            selection_count: 2,
            primary: Some(ids(&workbench, 1)[1].to_string()),
            item_count: 3,
        }
    );

    workbench
        .statuslines
        .receive(
            *id,
            Ok(StatusLine {
                left: vec![crate::workbench::presentation::span("2 of 3", "")],
                center: Vec::new(),
                right: Vec::new(),
            }),
        )
        .unwrap();
    let frame = workbench.render(&state, 32, 8).unwrap();
    assert_eq!(frame.rows.last().unwrap().spans[0].text, "2 of 3");
}
