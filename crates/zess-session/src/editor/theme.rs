use std::collections::HashMap;

use zess_ui::{
    JUMP_LABEL_STYLE, MATCH_STYLE, SELECTION_MATCH_STYLE, SELECTION_STYLE,
    StyleAttribute::{Bold, Italic},
    StyleColor, TextStyle,
};

const fn rgb(hex: u32) -> StyleColor {
    let [_, red, green, blue] = hex.to_be_bytes();
    StyleColor::Rgb { red, green, blue }
}

struct DiffPalette {
    added_line: StyleColor,
    deleted_line: StyleColor,
    selected_deleted_line: StyleColor,
}

impl DiffPalette {
    fn apply(
        &self,
        styles: &mut HashMap<String, TextStyle>,
        added_gutter: StyleColor,
        deleted_gutter: StyleColor,
    ) {
        for (role, background) in [
            ("diff.added", self.added_line),
            ("diff.added.gutter", added_gutter),
            ("diff.deleted", self.deleted_line),
            ("diff.deleted.gutter", deleted_gutter),
            ("diff.deleted.selected", self.selected_deleted_line),
        ] {
            styles.insert(
                role.into(),
                TextStyle {
                    background: Some(background),
                    ..TextStyle::default()
                },
            );
        }
    }
}

struct Palette {
    background: StyleColor,
    surface: StyleColor,
    selection: StyleColor,
    text: StyleColor,
    muted: StyleColor,
    red: StyleColor,
    green: StyleColor,
    yellow: StyleColor,
    orange: StyleColor,
    blue: StyleColor,
    cyan: StyleColor,
    purple: StyleColor,
    diff: DiffPalette,
}

impl Palette {
    fn apply(&self, styles: &mut HashMap<String, TextStyle>) {
        for (role, foreground, background, attributes) in [
            ("ui.background", self.text, Some(self.background), &[][..]),
            ("ui.heading", self.text, None, &[Bold]),
            (
                JUMP_LABEL_STYLE,
                self.background,
                Some(self.yellow),
                &[Bold],
            ),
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
        self.diff.apply(styles, self.green, self.red);
    }
}

const DEFAULT_DIFF: DiffPalette = DiffPalette {
    added_line: rgb(0x1e3928),
    deleted_line: rgb(0x431f28),
    selected_deleted_line: rgb(0x703343),
};

// https://github.com/catppuccin/palette/blob/main/palette.json
// Copyright (c) 2021 Catppuccin. See ../theme-licenses/MIT.
const CATPPUCCIN_MOCHA: Palette = Palette {
    background: rgb(0x1e1e2e),
    surface: rgb(0x313244),
    selection: rgb(0x45475a),
    text: rgb(0xcdd6f4),
    muted: rgb(0x9399b2),
    red: rgb(0xf38ba8),
    green: rgb(0xa6e3a1),
    yellow: rgb(0xf9e2af),
    orange: rgb(0xfab387),
    blue: rgb(0x89b4fa),
    cyan: rgb(0x94e2d5),
    purple: rgb(0xcba6f7),
    diff: DiffPalette {
        added_line: rgb(0x344839),
        deleted_line: rgb(0x492d3c),
        selected_deleted_line: rgb(0x723f56),
    },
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
    green: rgb(0xa1c181),
    yellow: rgb(0xdfc184),
    orange: rgb(0xbf956a),
    blue: rgb(0x73ade9),
    cyan: rgb(0x6eb4bf),
    purple: rgb(0xb477cf),
    diff: DiffPalette {
        added_line: rgb(0x39473a),
        deleted_line: rgb(0x4f363c),
        selected_deleted_line: rgb(0x73454c),
    },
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

    pub(super) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|theme| theme.name() == name)
    }

    pub(super) fn apply(&self, styles: &mut HashMap<String, TextStyle>) {
        match self {
            Self::Default => {
                DEFAULT_DIFF.apply(styles, StyleColor::Indexed(10), StyleColor::Indexed(9))
            }
            Self::CatppuccinMocha => CATPPUCCIN_MOCHA.apply(styles),
            Self::ZedOneDark => ZED_ONE_DARK.apply(styles),
        }
    }
}
