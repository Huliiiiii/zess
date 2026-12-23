use std::collections::{BTreeMap, HashMap};

use zess_ui::{
    JUMP_LABEL_STYLE, MATCH_STYLE, SELECTION_MATCH_STYLE, SELECTION_STYLE,
    StyleAttribute::{Bold, Italic},
    StyleColor, TerminalBlends, TextStyle,
};

const fn rgb(hex: u32) -> StyleColor {
    let [_, red, green, blue] = hex.to_be_bytes();
    StyleColor::Rgb { red, green, blue }
}

struct DiffPalette {
    added_line: StyleColor,
    added_word: StyleColor,
    deleted_line: StyleColor,
    deleted_word: StyleColor,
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
            ("diff.added.word", self.added_word),
            ("diff.added.gutter", added_gutter),
            ("diff.deleted", self.deleted_line),
            ("diff.deleted.word", self.deleted_word),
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

fn apply_hunk_markers(
    styles: &mut HashMap<String, TextStyle>,
    added: StyleColor,
    deleted: StyleColor,
    overlap: StyleColor,
) {
    for (role, foreground) in [
        ("added.marker", added),
        ("deleted.marker", deleted),
        ("diff.marker.overlap", overlap),
    ] {
        styles.insert(
            role.into(),
            TextStyle {
                foreground: Some(foreground),
                ..TextStyle::default()
            },
        );
    }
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
        apply_hunk_markers(styles, self.green, self.red, self.yellow);
    }
}

const DEFAULT_DIFF: DiffPalette = DiffPalette {
    added_line: rgb(0x1e3928),
    added_word: rgb(0x295937),
    deleted_line: rgb(0x431f28),
    deleted_word: rgb(0x692832),
    selected_deleted_line: rgb(0x703343),
};

// https://github.com/catppuccin/palette/blob/main/palette.json
// Copyright (c) 2021 Catppuccin. See ../theme-licenses/MIT.
const CATPPUCCIN_LATTE: Palette = Palette {
    background: rgb(0xeff1f5),
    surface: rgb(0xccd0da),
    selection: rgb(0xbcc0cc),
    text: rgb(0x4c4f69),
    muted: rgb(0x5c5f77),
    // Darken the accents for contrast against the light editor and diff backgrounds.
    red: rgb(0x990b2a),
    green: rgb(0x245a18),
    yellow: rgb(0x6d460e),
    orange: rgb(0xa03f07),
    blue: rgb(0x1955cb),
    cyan: rgb(0x0d5559),
    purple: rgb(0x7933d5),
    diff: DiffPalette {
        added_line: rgb(0xd1e3d3),
        added_word: rgb(0xa9d6ae),
        deleted_line: rgb(0xebd1db),
        deleted_word: rgb(0xefa9bb),
        selected_deleted_line: rgb(0xe8bbc8),
    },
};

const CATPPUCCIN_FRAPPE: Palette = Palette {
    background: rgb(0x303446),
    surface: rgb(0x414559),
    selection: rgb(0x51576d),
    text: rgb(0xc6d0f5),
    muted: rgb(0x949cbb),
    red: rgb(0xe78284),
    green: rgb(0xa6d189),
    yellow: rgb(0xe5c890),
    orange: rgb(0xef9f76),
    blue: rgb(0x8caaee),
    cyan: rgb(0x81c8be),
    purple: rgb(0xca9ee6),
    diff: DiffPalette {
        added_line: rgb(0x3c4d43),
        added_word: rgb(0x4b684b),
        deleted_line: rgb(0x503c4b),
        deleted_word: rgb(0x73404d),
        selected_deleted_line: rgb(0x654657),
    },
};

const CATPPUCCIN_MACCHIATO: Palette = Palette {
    background: rgb(0x24273a),
    surface: rgb(0x363a4f),
    selection: rgb(0x494d64),
    text: rgb(0xcad3f5),
    muted: rgb(0x939ab7),
    red: rgb(0xed8796),
    green: rgb(0xa6da95),
    yellow: rgb(0xeed49f),
    orange: rgb(0xf5a97f),
    blue: rgb(0x8aadf4),
    cyan: rgb(0x8bd5ca),
    purple: rgb(0xc6a0f6),
    diff: DiffPalette {
        added_line: rgb(0x354637),
        added_word: rgb(0x466443),
        deleted_line: rgb(0x483043),
        deleted_word: rgb(0x71364d),
        selected_deleted_line: rgb(0x623b50),
    },
};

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
        added_word: rgb(0x446a49),
        deleted_line: rgb(0x492d3c),
        deleted_word: rgb(0x703245),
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
        added_word: rgb(0x486747),
        deleted_line: rgb(0x4f363c),
        deleted_word: rgb(0x71383f),
        selected_deleted_line: rgb(0x73454c),
    },
};

#[derive(Default)]
pub(super) enum Theme {
    #[default]
    Default,
    CatppuccinLatte,
    CatppuccinFrappe,
    CatppuccinMacchiato,
    CatppuccinMocha,
    ZedOneDark,
}

impl Theme {
    pub(super) const ALL: [Self; 6] = [
        Self::Default,
        Self::CatppuccinLatte,
        Self::CatppuccinFrappe,
        Self::CatppuccinMacchiato,
        Self::CatppuccinMocha,
        Self::ZedOneDark,
    ];

    pub(super) const fn name(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::CatppuccinLatte => "catppuccin-latte",
            Self::CatppuccinFrappe => "catppuccin-frappe",
            Self::CatppuccinMacchiato => "catppuccin-macchiato",
            Self::CatppuccinMocha => "catppuccin-mocha",
            Self::ZedOneDark => "zed-one-dark",
        }
    }

    pub(super) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|theme| theme.name() == name)
    }

    pub(super) fn palette(
        &self,
        overrides: Option<&BTreeMap<String, TextStyle>>,
    ) -> (HashMap<String, TextStyle>, TerminalBlends) {
        let mut styles = HashMap::new();
        match self {
            Self::Default => {
                DEFAULT_DIFF.apply(&mut styles, StyleColor::Indexed(10), StyleColor::Indexed(9));
                apply_hunk_markers(
                    &mut styles,
                    rgb(0x4ae170),
                    rgb(0xff535e),
                    StyleColor::Indexed(11),
                );
            }
            Self::CatppuccinLatte => CATPPUCCIN_LATTE.apply(&mut styles),
            Self::CatppuccinFrappe => CATPPUCCIN_FRAPPE.apply(&mut styles),
            Self::CatppuccinMacchiato => CATPPUCCIN_MACCHIATO.apply(&mut styles),
            Self::CatppuccinMocha => CATPPUCCIN_MOCHA.apply(&mut styles),
            Self::ZedOneDark => ZED_ONE_DARK.apply(&mut styles),
        }

        let terminal_blends = apply_staged_diff_colors(&mut styles, overrides);
        (styles, terminal_blends)
    }
}

fn apply_staged_diff_colors(
    styles: &mut HashMap<String, TextStyle>,
    overrides: Option<&BTreeMap<String, TextStyle>>,
) -> TerminalBlends {
    let configured = |role: &str| overrides.and_then(|overrides| overrides.get(role));
    let channels = |color| match color {
        StyleColor::Rgb { red, green, blue } => Some([red, green, blue]),
        StyleColor::Default | StyleColor::Indexed(_) => None,
    };

    // Indexed colors have no known RGB value. Use the built-in palette for mixing.
    let palette_background = styles
        .get("ui.background")
        .and_then(|style| style.background);
    let background = configured("ui.background")
        .and_then(|style| style.background)
        .or(palette_background);
    let background = match background {
        None | Some(StyleColor::Default) => None,
        Some(StyleColor::Indexed(_)) => {
            Some(palette_background.and_then(channels).unwrap_or([0; 3]))
        }
        Some(StyleColor::Rgb { red, green, blue }) => Some([red, green, blue]),
    };

    let mut blends = TerminalBlends::default();
    for role in [
        "diff.added",
        "diff.added.word",
        "diff.deleted",
        "diff.deleted.word",
    ] {
        let color = configured(role)
            .and_then(|style| style.background)
            .and_then(channels)
            .or_else(|| styles[role].background.and_then(channels))
            .expect("built-in diff backgrounds should be RGB");
        blends.backgrounds.insert(format!("{role}.staged"), color);
    }

    for role in ["added.marker", "deleted.marker"] {
        let color = configured(role)
            .and_then(|style| style.foreground)
            .and_then(channels)
            .or_else(|| styles[role].foreground.and_then(channels))
            .expect("built-in diff marker foregrounds should be RGB");
        blends.foregrounds.insert(format!("{role}.staged"), color);
    }

    if let Some(background) = background {
        blends.apply(styles, background);
        return TerminalBlends::default();
    }

    // Keep a complete palette for terminals that never report their background.
    blends.apply(styles, [0; 3]);
    blends
        .backgrounds
        .retain(|role, _| configured(role).is_none_or(|style| style.background.is_none()));
    blends
        .foregrounds
        .retain(|role, _| configured(role).is_none_or(|style| style.foreground.is_none()));
    blends
}
