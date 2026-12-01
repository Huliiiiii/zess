use zess_protocol::{CommandAction, CommandOutcome, CommandTarget, SessionDelta};
use zess_ui::StyleColor;

use super::*;

#[test]
fn theme_commands_publish_the_selected_palette_and_restore_the_default() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    let mut terminal = session.snapshot();
    let default_styles = terminal.styles.clone();
    let target = CommandTarget::Document {
        buffer_id: terminal.workspace.current.unwrap(),
    };

    for (name, red, green, blue) in [
        ("catppuccin-mocha", 30, 30, 46),
        ("zed-one-dark", 40, 44, 51),
    ] {
        let outcome = session.begin_operation(
            name,
            &CommandAction::Request {
                target: target.clone(),
                request: HostRequest::Action {
                    name: "theme".into(),
                    argument: json!({"argument": name}),
                },
            },
        );
        assert!(matches!(outcome, Some(CommandOutcome::Message { .. })));

        SessionDelta::between(&terminal, &session.snapshot()).apply(&mut terminal);
        assert_eq!(
            terminal.styles["ui.background"].background,
            Some(StyleColor::Rgb { red, green, blue })
        );
    }

    session.command("theme").unwrap();
    let listing = &session.client_state.message;
    assert!(listing.contains("Theme: zed-one-dark"));
    assert!(listing.contains("default, catppuccin-mocha, zed-one-dark"));

    let error = session.command("theme missing").unwrap_err().to_string();
    assert!(error.contains("Unknown theme \"missing\""), "{error}");
    assert_eq!(session.snapshot().styles, terminal.styles);

    session.command("theme default").unwrap();
    SessionDelta::between(&terminal, &session.snapshot()).apply(&mut terminal);
    assert_eq!(terminal.styles, default_styles);
}
