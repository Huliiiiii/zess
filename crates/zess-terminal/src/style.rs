use std::{collections::HashMap, io::Write};

use anyhow::Result;
use crossterm::{
    queue,
    style::{Attribute, Color, SetAttribute, SetBackgroundColor, SetForegroundColor},
};
use zess_ui::{
    JUMP_LABEL_STYLE, MATCH_STYLE, SELECTION_MATCH_STYLE, SELECTION_STYLE, SelectionStyle,
    StyleAttribute, StyleColor, TextStyle,
};

mod contrast;
pub(crate) use contrast::DiffContrast;

#[cfg(test)]
mod tests;

pub(super) fn uses_terminal_background(styles: &HashMap<String, TextStyle>) -> bool {
    matches!(
        styles
            .get("ui.background")
            .and_then(|style| style.background),
        None | Some(StyleColor::Default)
    )
}

fn scoped_style<'a>(
    mut role: &str,
    styles: &'a HashMap<String, TextStyle>,
) -> Option<&'a TextStyle> {
    loop {
        if let Some(style) = styles.get(role) {
            return Some(style);
        }
        role = role.rsplit_once('.')?.0;
    }
}

pub fn resolve_in(role: &str, styles: &HashMap<String, TextStyle>) -> TextStyle {
    if let Some(style) = styles.get(role) {
        return style.clone();
    }
    let Some(SelectionStyle::Scoped(semantic)) = SelectionStyle::parse(role) else {
        return scoped_style(role, styles)
            .cloned()
            .unwrap_or_else(|| resolve(role));
    };
    let mut style = scoped_style(semantic, styles)
        .cloned()
        .unwrap_or_else(|| resolve(role));
    style.background = styles
        .get("ui.row.selected")
        .and_then(|style| style.background)
        .or_else(|| {
            styles.get(SELECTION_STYLE).map_or_else(
                || resolve(SELECTION_STYLE).background,
                |style| style.background,
            )
        });
    style
}

pub(super) fn apply(stdout: &mut impl Write, style: &TextStyle) -> Result<()> {
    queue!(
        stdout,
        SetAttribute(Attribute::Reset),
        SetForegroundColor(color(style.foreground.unwrap_or_default())),
        SetBackgroundColor(color(style.background.unwrap_or_default()))
    )?;
    for attribute in &style.attributes {
        let attribute = match attribute {
            StyleAttribute::Bold => Attribute::Bold,
            StyleAttribute::Dim => Attribute::Dim,
            StyleAttribute::Italic => Attribute::Italic,
            StyleAttribute::Underline => Attribute::Underlined,
            StyleAttribute::Blink => Attribute::SlowBlink,
            StyleAttribute::Reverse => Attribute::Reverse,
            StyleAttribute::Strike => Attribute::CrossedOut,
        };
        queue!(stdout, SetAttribute(attribute))?;
    }
    Ok(())
}

pub(super) fn resolve(role: &str) -> TextStyle {
    if role == SELECTION_MATCH_STYLE {
        return TextStyle {
            foreground: Some(StyleColor::Indexed(11)),
            background: Some(StyleColor::Indexed(8)),
            attributes: vec![StyleAttribute::Bold],
            ..TextStyle::default()
        };
    }
    match SelectionStyle::parse(role) {
        Some(SelectionStyle::Base) => {
            return TextStyle {
                foreground: Some(StyleColor::Indexed(15)),
                background: Some(StyleColor::Indexed(8)),
                ..TextStyle::default()
            };
        }
        Some(SelectionStyle::Scoped(semantic)) => {
            let mut style = resolve(semantic);
            style.background = Some(StyleColor::Indexed(8));
            return style;
        }
        None => {}
    }
    let popup_background = Some(StyleColor::Rgb {
        red: 37,
        green: 40,
        blue: 48,
    });
    let (foreground, background, bold) = match role {
        "ui.heading" => (Some(15), None, true),
        "ui.virtual.inlay-hint"
        | "ui.virtual.inlay-hint.type"
        | "ui.virtual.inlay-hint.parameter" => (Some(8), None, false),
        MATCH_STYLE => (Some(11), None, true),
        JUMP_LABEL_STYLE => (Some(0), Some(StyleColor::Indexed(11)), true),
        "status.normal" => (Some(0), Some(StyleColor::Indexed(14)), true),
        "status.insert" => (Some(0), Some(StyleColor::Indexed(10)), true),
        "status.select" => (Some(0), Some(StyleColor::Indexed(13)), true),
        "status.inactive" | "popup.secondary" => (Some(7), popup_background, false),
        "linenr.current" => (Some(15), None, false),
        "diff.selection" => (Some(14), None, false),
        "popup.match" => (Some(11), popup_background, true),
        "popup" => (Some(15), popup_background, false),
        _ => match role.split('.').next().unwrap_or(role) {
            "primary" => (Some(0), Some(StyleColor::Indexed(11)), true),
            "cursor" => (Some(0), Some(StyleColor::Indexed(15)), true),
            "comment" | "linenr" | "window" => (Some(8), None, false),
            "string" | "added" => (Some(10), None, false),
            "keyword" => (Some(14), None, true),
            "type" | "modified" => (Some(11), None, false),
            "function" | "directory" => (Some(12), None, true),
            "constant" | "symbol" => (Some(13), None, false),
            "operator" => (Some(14), None, false),
            "deleted" => (Some(9), None, false),
            "warn" | "warning" | "pending" => (Some(11), None, true),
            "status" => (
                Some(15),
                Some(StyleColor::Rgb {
                    red: 62,
                    green: 66,
                    blue: 78,
                }),
                false,
            ),
            "error" => (Some(9), None, true),
            _ => (None, None, false),
        },
    };
    let mut attributes = Vec::new();
    if bold {
        attributes.push(StyleAttribute::Bold);
    }
    TextStyle {
        foreground: foreground.map(StyleColor::Indexed),
        background,
        attributes,
        ..TextStyle::default()
    }
}

pub(super) const fn color(color: StyleColor) -> Color {
    match color {
        StyleColor::Default => Color::Reset,
        StyleColor::Indexed(index) => Color::AnsiValue(index),
        StyleColor::Rgb { red, green, blue } => Color::Rgb {
            r: red,
            g: green,
            b: blue,
        },
    }
}
