mod catppuccin;
mod zed_one_dark;

use std::collections::{BTreeMap, HashMap};

use zess_ui::{
    MATCH_STYLE, SELECTION_MATCH_STYLE, SELECTION_STYLE, StyleAttribute, StyleColor,
    TerminalBlends, TextStyle, WRAP_INDICATOR_STYLE,
};

const fn rgb(hex: u32) -> StyleColor {
    let [_, red, green, blue] = hex.to_be_bytes();
    StyleColor::Rgb { red, green, blue }
}

const fn channels(color: StyleColor) -> Option<[u8; 3]> {
    match color {
        StyleColor::Rgb { red, green, blue } => Some([red, green, blue]),
        StyleColor::Default | StyleColor::Indexed(_) => None,
    }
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
        apply_backgrounds(
            styles,
            &[
                ("diff.added", self.added_line),
                ("diff.added.word", self.added_word),
                ("diff.added.gutter", added_gutter),
                ("diff.deleted", self.deleted_line),
                ("diff.deleted.word", self.deleted_word),
                ("diff.deleted.gutter", deleted_gutter),
                ("diff.deleted.selected", self.selected_deleted_line),
            ],
        );
    }
}

fn apply_backgrounds(styles: &mut HashMap<String, TextStyle>, roles: &[(&str, StyleColor)]) {
    for &(role, background) in roles {
        styles.insert(
            role.into(),
            TextStyle {
                background: Some(background),
                ..TextStyle::default()
            },
        );
    }
}

fn apply_styles(
    styles: &mut HashMap<String, TextStyle>,
    roles: &[(&str, StyleColor, Option<StyleColor>, &[StyleAttribute])],
) {
    for &(role, foreground, background, attributes) in roles {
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

fn apply_hunk_markers(
    styles: &mut HashMap<String, TextStyle>,
    added: StyleColor,
    deleted: StyleColor,
) {
    apply_styles(
        styles,
        &[
            ("added.marker", added, None, &[]),
            ("deleted.marker", deleted, None, &[]),
        ],
    );
}

const DEFAULT_DIFF: DiffPalette = DiffPalette {
    added_line: rgb(0x1e3928),
    added_word: rgb(0x295937),
    deleted_line: rgb(0x431f28),
    deleted_word: rgb(0x692832),
    selected_deleted_line: rgb(0x703343),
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
                apply_styles(
                    &mut styles,
                    &[
                        ("diff.filler", StyleColor::Indexed(8), None, &[]),
                        (
                            "git.unpushed",
                            StyleColor::Indexed(14),
                            None,
                            &[StyleAttribute::Bold],
                        ),
                        ("git.pushed", StyleColor::Indexed(8), None, &[]),
                        (
                            "selection.git.pushed",
                            StyleColor::Indexed(7),
                            Some(StyleColor::Indexed(8)),
                            &[],
                        ),
                        (WRAP_INDICATOR_STYLE, StyleColor::Indexed(8), None, &[]),
                    ],
                );
                DEFAULT_DIFF.apply(&mut styles, StyleColor::Indexed(10), StyleColor::Indexed(9));
                apply_hunk_markers(&mut styles, rgb(0x4ae170), rgb(0xff535e));
            }
            Self::CatppuccinLatte => catppuccin::LATTE.apply(&mut styles),
            Self::CatppuccinFrappe => catppuccin::FRAPPE.apply(&mut styles),
            Self::CatppuccinMacchiato => catppuccin::MACCHIATO.apply(&mut styles),
            Self::CatppuccinMocha => catppuccin::MOCHA.apply(&mut styles),
            Self::ZedOneDark => zed_one_dark::apply(&mut styles, overrides),
        }

        if !matches!(self, Self::Default) {
            apply_selected_rows(&mut styles, overrides);
        }
        let terminal_blends = apply_staged_diff_colors(&mut styles, overrides);
        (styles, terminal_blends)
    }
}

fn apply_selected_rows(
    styles: &mut HashMap<String, TextStyle>,
    overrides: Option<&BTreeMap<String, TextStyle>>,
) {
    let configured = |role: &str| overrides.and_then(|overrides| overrides.get(role));
    let background = configured("ui.row.selected")
        .and_then(|style| style.background)
        .or_else(|| configured(SELECTION_STYLE).and_then(|style| style.background))
        .or_else(|| {
            styles
                .get("ui.row.selected")
                .and_then(|style| style.background)
        })
        .or_else(|| styles[SELECTION_STYLE].background);
    styles
        .entry("ui.row.selected".into())
        .or_default()
        .background = background;

    // Git supplies explicit selected styles, so these roles bypass the terminal's
    // usual composition of the semantic foreground and the row background.
    for (source, selected) in [
        ("git.added", "selection.git.added"),
        ("git.deleted", "selection.git.deleted"),
        (MATCH_STYLE, SELECTION_MATCH_STYLE),
    ] {
        let mut style = styles[source].clone();
        if let Some(custom) = configured(source) {
            style = style.patch(custom);
        }
        style.background = background;
        styles.insert(selected.into(), style);
    }
}

fn apply_staged_diff_colors(
    styles: &mut HashMap<String, TextStyle>,
    overrides: Option<&BTreeMap<String, TextStyle>>,
) -> TerminalBlends {
    let configured = |role: &str| overrides.and_then(|overrides| overrides.get(role));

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

    // Keep a theme's own staged colors unless the user replaced the source color.
    let mut blends = TerminalBlends::default();
    for (role, marker) in [
        ("diff.added", None),
        ("diff.added.word", None),
        ("diff.added.gutter", Some("added.marker")),
        ("diff.deleted", None),
        ("diff.deleted.word", None),
        ("diff.deleted.gutter", Some("deleted.marker")),
    ] {
        let staged = format!("{role}.staged");
        let custom = configured(role)
            .and_then(|style| style.background)
            .and_then(channels);
        if custom.is_none() && styles.contains_key(&staged) {
            continue;
        }
        let color = custom
            .or_else(|| styles[role].background.and_then(channels))
            .or_else(|| {
                marker
                    .and_then(|role| styles[role].foreground)
                    .and_then(channels)
            })
            .expect("each built-in diff background or its gutter marker should provide RGB");
        blends.backgrounds.insert(staged, color);
    }

    for role in ["added.marker", "deleted.marker"] {
        let staged = format!("{role}.staged");
        let custom = configured(role)
            .and_then(|style| style.foreground)
            .and_then(channels);
        if custom.is_none() && styles.contains_key(&staged) {
            continue;
        }
        let color = custom
            .or_else(|| styles[role].foreground.and_then(channels))
            .expect("built-in diff marker foregrounds should be RGB");
        blends.foregrounds.insert(staged, color);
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
