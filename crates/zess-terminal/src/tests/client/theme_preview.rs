use zess_plugin::CommandScope;
use zess_ui::{StyleColor, TextStyle, ThemeStyleLayer};

use super::*;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The render trace follows a session color update through preview cancellation and rejection so both paths can be checked against the latest colors."
)]
fn a_theme_preview_uses_the_latest_session_colors_after_cancellation_or_rejection() {
    crossterm::style::force_color_output(true);
    let mut registry = Registry::<()>::default();
    registry.register_command(
        "theme",
        "Set or list session themes",
        CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.set_command_argument_completions("theme", vec!["catppuccin-latte".into()]);
    for (mode, key, command) in [
        ("normal", ":", "command-prompt"),
        ("prompt", "Tab", "prompt.complete-next"),
        ("prompt", "Enter", "prompt.submit"),
        ("prompt", "Esc", "prompt.cancel"),
    ] {
        registry.register_action(
            command,
            "",
            CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding("global", mode, &[key], command);
    }
    let mut bindings = registry.binding_catalog();
    let background = |red, green, blue| TextStyle {
        background: Some(StyleColor::Rgb { red, green, blue }),
        ..Default::default()
    };
    bindings.themes.insert(
        "catppuccin-latte".into(),
        ThemeStyleLayer {
            palette: [("ui.background".into(), background(21, 22, 23))].into(),
            overrides: [("ui.background".into(), background(31, 32, 33))].into(),
        },
    );
    let mut initial = view_state(
        BufferKind::Data {
            name: "review".into(),
        },
        ViewContent::Items { rows: Vec::new() },
        &["global", "data", "review"],
    );
    initial
        .styles
        .insert("ui.background".into(), background(11, 12, 13));
    let mut updated = initial.clone();
    updated
        .styles
        .insert("ui.background".into(), background(41, 42, 43));
    let delta = zess_protocol::SessionDelta::between(&initial, &updated);
    let receipt = |request_id| ServerMessage::CommandResult {
        request_id: RequestId(request_id),
        server_instance: ServerInstanceId("server".into()),
        result: OperationResult::Completed {
            outcome: CommandOutcome::Failed {
                error: zess_error::ErrorReport::message("Theme rejected"),
            },
            state_revision: 2,
        },
    };
    let phase = Arc::new(Phase::default());
    let stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                0,
                vec![attached(), snapshot_with_bindings(1, initial, bindings)],
            ),
            (
                3,
                vec![ServerMessage::Delta {
                    session_id: SessionId("session".into()),
                    server_instance: ServerInstanceId("server".into()),
                    base_revision: 1,
                    state_revision: 2,
                    delta,
                }],
            ),
            (8, vec![receipt(99)]),
            (10, vec![receipt(1)]),
            (11, vec![ServerMessage::Exited]),
        ],
        None,
    );
    let output = stream.output.clone();
    let mut terminal = ScriptedTerminal {
        phase,
        events: VecDeque::from([
            key(KeyCode::Char(':')),
            Some(Event::Paste("theme catppuccin-l".into())),
            key(KeyCode::Tab),
            key(KeyCode::Esc),
            key(KeyCode::Char(':')),
            Some(Event::Paste("theme catppuccin-latte".into())),
            key(KeyCode::Enter),
            None,
            None,
            None,
            None,
        ]),
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
    )
    .unwrap();

    let commands = messages(&output)
        .into_iter()
        .filter_map(|message| match message {
            ClientMessage::Command {
                request_id, action, ..
            } => Some((request_id, action)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        matches!(
            commands.as_slice(),
            [(
                RequestId(1),
                CommandAction::SetTheme { name, .. }
            )] if name == "catppuccin-latte"
        ),
        "{commands:?}"
    );

    let output = String::from_utf8(terminal.output).unwrap();
    let error = output.find("Theme rejected").unwrap();
    let rejection_frame = output[..error].rfind("\x1b[?2026h").unwrap();
    let background_changes = |output: &str| {
        let mut changes = output
            .match_indices("\x1b[48;2;")
            .filter_map(|(start, _)| {
                let color = output[start + "\x1b[48;2;".len()..].split_once('m')?.0;
                matches!(color, "11;12;13" | "31;32;33" | "41;42;43").then(|| color.to_owned())
            })
            .collect::<Vec<_>>();
        changes.dedup();
        changes
    };
    assert_eq!(
        background_changes(&output[..rejection_frame]),
        ["11;12;13", "31;32;33", "41;42;43", "31;32;33"]
    );
    assert_eq!(background_changes(&output[rejection_frame..]), ["41;42;43"]);
}
