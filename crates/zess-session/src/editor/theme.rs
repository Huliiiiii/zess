use std::collections::HashMap;

use zess_ui::{
    MATCH_STYLE, SELECTION_MATCH_STYLE, SELECTION_STYLE,
    StyleAttribute::{Bold, Italic},
    StyleColor, TextStyle,
};

const fn rgb(hex: u32) -> StyleColor {
    let [_, red, green, blue] = hex.to_be_bytes();
    StyleColor::Rgb { red, green, blue }
}

struct Palette {
    background: StyleColor,
    surface: StyleColor,
    selection: StyleColor,
    text: StyleColor,
    muted: StyleColor,
    red: StyleColor,
    deleted_line: StyleColor,
    selected_deleted_line: StyleColor,
    green: StyleColor,
    yellow: StyleColor,
    orange: StyleColor,
    blue: StyleColor,
    cyan: StyleColor,
    purple: StyleColor,
}

impl Palette {
    fn apply(&self, styles: &mut HashMap<String, TextStyle>) {
        for (role, foreground, background, attributes) in [
            ("ui.background", self.text, Some(self.background), &[][..]),
            ("ui.heading", self.text, None, &[Bold]),
            ("window", self.muted, None, &[]),
            ("linenr", self.muted, None, &[]),
            ("linenr.current", self.text, None, &[]),
            ("cursor", self.background, Some(self.text), &[Bold]),
            ("primary", self.background, Some(self.yellow), &[Bold]),
            (SELECTION_STYLE, self.text, Some(self.selection), &[]),
            (MATCH_STYLE, self.yellow, None, &[Bold]),
            (
                SELECTION_MATCH_STYLE,
                self.yellow,
                Some(self.selection),
                &[Bold],
            ),
            ("popup", self.text, Some(self.surface), &[]),
            ("popup.secondary", self.muted, Some(self.surface), &[]),
            ("popup.match", self.yellow, Some(self.surface), &[Bold]),
            ("status", self.text, Some(self.surface), &[]),
            ("status.inactive", self.muted, Some(self.surface), &[]),
            ("status.normal", self.background, Some(self.blue), &[Bold]),
            ("status.insert", self.background, Some(self.green), &[Bold]),
            ("status.select", self.background, Some(self.purple), &[Bold]),
            ("directory", self.blue, None, &[Bold]),
            ("comment", self.muted, None, &[Italic]),
            ("string", self.green, None, &[]),
            ("keyword", self.purple, None, &[Bold]),
            ("type", self.yellow, None, &[]),
            ("function", self.blue, None, &[Bold]),
            ("constructor", self.blue, None, &[]),
            ("constant", self.orange, None, &[]),
            ("symbol", self.orange, None, &[]),
            ("operator", self.cyan, None, &[]),
            ("added", self.green, None, &[]),
            ("deleted", self.red, None, &[]),
            ("modified", self.yellow, None, &[]),
            ("git.added", self.green, None, &[]),
            ("git.deleted", self.red, None, &[]),
            ("selection.git.added", self.green, Some(self.selection), &[]),
            ("selection.git.deleted", self.red, Some(self.selection), &[]),
            ("diff.selection", self.cyan, None, &[]),
            ("diff.hunk", self.blue, None, &[]),
            ("diff.deleted", self.text, Some(self.deleted_line), &[]),
            (
                "diff.deleted.selected",
                self.text,
                Some(self.selected_deleted_line),
                &[],
            ),
            ("pending", self.yellow, None, &[Bold]),
            ("warn", self.yellow, None, &[Bold]),
            ("warning", self.yellow, None, &[Bold]),
            ("error", self.red, None, &[Bold]),
        ] {
            styles.insert(
                role.into(),
                TextStyle {
                    foreground: Some(foreground),
                    background,
                    attributes: attributes.to_vec(),
                    ..TextStyle::default()
                },
            );
        }
    }
}

// https://github.com/catppuccin/palette/blob/main/palette.json
// Copyright (c) 2021 Catppuccin. See ../theme-licenses/MIT.
const CATPPUCCIN_MOCHA: Palette = Palette {
    background: rgb(0x1e1e2e),
    surface: rgb(0x313244),
    selection: rgb(0x45475a),
    text: rgb(0xcdd6f4),
    muted: rgb(0x9399b2),
    red: rgb(0xf38ba8),
    deleted_line: rgb(0x492d3c),
    selected_deleted_line: rgb(0x723f56),
    green: rgb(0xa6e3a1),
    yellow: rgb(0xf9e2af),
    orange: rgb(0xfab387),
    blue: rgb(0x89b4fa),
    cyan: rgb(0x94e2d5),
    purple: rgb(0xcba6f7),
};

// https://github.com/zed-industries/zed/blob/main/assets/themes/one/one.json
// Copyright (c) 2014 GitHub Inc. See ../theme-licenses/MIT.
const ZED_ONE_DARK: Palette = Palette {
    background: rgb(0x282c33),
    surface: rgb(0x2f343e),
    selection: rgb(0x454a56),
    text: rgb(0xacb2be),
    muted: rgb(0xa9afbc),
    red: rgb(0xd07277),
    deleted_line: rgb(0x4f363c),
    selected_deleted_line: rgb(0x73454c),
    green: rgb(0xa1c181),
    yellow: rgb(0xdfc184),
    orange: rgb(0xbf956a),
    blue: rgb(0x73ade9),
    cyan: rgb(0x6eb4bf),
    purple: rgb(0xb477cf),
};

#[derive(Default)]
pub(super) enum Theme {
    #[default]
    Default,
    CatppuccinMocha,
    ZedOneDark,
}

impl Theme {
    pub(super) const ALL: [Self; 3] = [Self::Default, Self::CatppuccinMocha, Self::ZedOneDark];

    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::CatppuccinMocha => "catppuccin-mocha",
            Self::ZedOneDark => "zed-one-dark",
        }
    }

    pub(super) fn apply(&self, styles: &mut HashMap<String, TextStyle>) {
        match self {
            Self::Default => {}
            Self::CatppuccinMocha => CATPPUCCIN_MOCHA.apply(styles),
            Self::ZedOneDark => ZED_ONE_DARK.apply(styles),
        }
    }
}
