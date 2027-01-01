use std::collections::{BTreeMap, HashMap};

use zess_ui::{
    JUMP_LABEL_STYLE, MATCH_STYLE, SELECTION_STYLE,
    StyleAttribute::{Bold, Italic, Strike},
    StyleColor, TextStyle, WRAP_INDICATOR_STYLE,
};

use super::{DiffPalette, apply_backgrounds, apply_hunk_markers, apply_styles, channels, rgb};

// https://github.com/zed-industries/zed/blob/v1.33.0/assets/themes/one/one.json
// Copyright (c) 2014 GitHub Inc. See ../../theme-licenses/MIT.
const BACKGROUND: StyleColor = rgb(0x282c33);
const FOREGROUND: StyleColor = rgb(0xacb2be);
const TEXT: StyleColor = rgb(0xdce0e5);
const MUTED: StyleColor = rgb(0xa9afbc);
const SURFACE: StyleColor = rgb(0x2f343e);
const STATUS_BAR: StyleColor = rgb(0x3b414d);
const ACCENT: StyleColor = rgb(0x74ade8);
const ADDED: u32 = 0x27a657;
const DELETED: u32 = 0xe06c76;
const MODIFIED: StyleColor = rgb(0xd3b020);

pub(super) fn apply(
    styles: &mut HashMap<String, TextStyle>,
    overrides: Option<&BTreeMap<String, TextStyle>>,
) {
    let background = overrides
        .and_then(|styles| styles.get("ui.background"))
        .and_then(|style| style.background)
        .and_then(channels)
        .or_else(|| channels(BACKGROUND))
        .expect("One Dark has an RGB editor background");
    let selection = blend(background, 0x74ade8, 0x3d, 255);
    apply_backgrounds(
        styles,
        &[
            ("ui.sidebar", SURFACE),
            ("ui.row.selected", rgb(0x343d4b)),
            (SELECTION_STYLE, selection),
        ],
    );
    apply_styles(
        styles,
        &[
            ("ui.background", FOREGROUND, Some(BACKGROUND), &[]),
            ("ui.heading", TEXT, None, &[Bold]),
            ("ui.sidebar.directory", MUTED, None, &[]),
            (JUMP_LABEL_STYLE, BACKGROUND, Some(ACCENT), &[Bold]),
            ("window", rgb(0x464b57), None, &[]),
            ("linenr", rgb(0x4e5a5f), None, &[]),
            ("linenr.current", rgb(0xd0d4da), None, &[]),
            ("cursor", BACKGROUND, Some(ACCENT), &[]),
            ("primary", BACKGROUND, Some(rgb(0xdfc184)), &[Bold]),
            (MATCH_STYLE, ACCENT, None, &[Bold]),
            ("popup", TEXT, Some(SURFACE), &[]),
            ("popup.secondary", MUTED, Some(SURFACE), &[]),
            ("popup.match", ACCENT, Some(SURFACE), &[Bold]),
            ("status", TEXT, Some(STATUS_BAR), &[]),
            ("status.diff", TEXT, Some(SURFACE), &[]),
            ("status.inactive", MUTED, Some(STATUS_BAR), &[]),
            ("status.normal", BACKGROUND, Some(ACCENT), &[Bold]),
            ("status.insert", BACKGROUND, Some(rgb(0xa1c181)), &[Bold]),
            ("status.select", BACKGROUND, Some(rgb(0xb477cf)), &[Bold]),
            ("directory", MUTED, None, &[]),
            ("symbol", rgb(0xbf956a), None, &[]),
            ("added", rgb(ADDED), None, &[]),
            ("deleted", rgb(DELETED), None, &[]),
            ("modified", MODIFIED, None, &[]),
            ("git.added", rgb(ADDED), None, &[]),
            ("git.deleted", rgb(DELETED), None, &[]),
            ("git.unpushed", ACCENT, None, &[Bold]),
            ("git.pushed", MUTED, None, &[]),
            ("diff.filler", STATUS_BAR, None, &[]),
            ("diff.selection", ACCENT, None, &[]),
            ("diff.hunk", ACCENT, None, &[]),
            ("pending", rgb(0xdec184), None, &[Bold]),
            ("warn", rgb(0xdec184), None, &[]),
            ("warning", rgb(0xdec184), None, &[]),
            ("error", rgb(0xd07277), None, &[]),
            (WRAP_INDICATOR_STYLE, MUTED, None, &[]),
        ],
    );
    apply_syntax(styles);
    apply_diff(styles, background, selection);
}

fn apply_syntax(styles: &mut HashMap<String, TextStyle>) {
    apply_styles(
        styles,
        &[
            ("attribute", ACCENT, None, &[]),
            ("type", rgb(0x6eb4bf), None, &[]),
            ("constructor", rgb(0x73ade9), None, &[]),
            ("constant", rgb(0xdfc184), None, &[]),
            ("constant.numeric", rgb(0xbf956a), None, &[]),
            ("constant.builtin.boolean", rgb(0xbf956a), None, &[]),
            ("constant.character", rgb(0xa1c181), None, &[]),
            ("constant.character.escape", rgb(0x878e98), None, &[]),
            ("string", rgb(0xa1c181), None, &[]),
            ("string.regexp", rgb(0xbf956a), None, &[]),
            ("string.special", rgb(0xbf956a), None, &[]),
            ("comment", rgb(0x5d636f), None, &[]),
            ("comment.line.documentation", rgb(0x878e98), None, &[]),
            ("comment.block.documentation", rgb(0x878e98), None, &[]),
            ("variable", FOREGROUND, None, &[]),
            ("variable.parameter", rgb(0xd07277), None, &[]),
            ("variable.builtin", rgb(0xbf956a), None, &[]),
            ("variable.other.member", rgb(0xd07277), None, &[]),
            ("label", ACCENT, None, &[]),
            ("punctuation", FOREGROUND, None, &[]),
            ("punctuation.bracket", rgb(0xb2b9c6), None, &[]),
            ("punctuation.delimiter", rgb(0xb2b9c6), None, &[]),
            ("punctuation.special", rgb(0xb1574b), None, &[]),
            ("keyword", rgb(0xb477cf), None, &[]),
            ("operator", rgb(0x6eb4bf), None, &[]),
            ("function", rgb(0x73ade9), None, &[]),
            ("function.macro", ACCENT, None, &[]),
            ("tag", ACCENT, None, &[]),
            ("namespace", TEXT, None, &[]),
            ("special", ACCENT, None, &[]),
            ("markup.heading", rgb(0xd07277), None, &[]),
            ("markup.list", rgb(0xd07277), None, &[]),
            ("markup.bold", rgb(0xbf956a), None, &[Bold]),
            ("markup.italic", ACCENT, None, &[Italic]),
            ("markup.strikethrough", FOREGROUND, None, &[Strike]),
            ("markup.link.url", rgb(0x6eb4bf), None, &[]),
            ("markup.link.text", rgb(0x73ade9), None, &[Italic]),
            ("markup.raw", rgb(0xa1c181), None, &[]),
            ("diff.plus", rgb(0x98c379), None, &[]),
            ("diff.minus", rgb(0xe06c75), None, &[]),
        ],
    );
}

fn blend(background: [u8; 3], color: u32, opacity: u16, scale: u16) -> StyleColor {
    let [_, red, green, blue] = color.to_be_bytes();
    let channel = |base: u8, tint: u8| {
        let weighted = u16::from(base) * (scale - opacity) + u16::from(tint) * opacity;
        u8::try_from((weighted + scale / 2) / scale)
            .expect("a weighted average of two RGB channels fits u8")
    };
    StyleColor::Rgb {
        red: channel(background[0], red),
        green: channel(background[1], green),
        blue: channel(background[2], blue),
    }
}

fn apply_diff(styles: &mut HashMap<String, TextStyle>, background: [u8; 3], selection: StyleColor) {
    // One Dark inherits line tints from its version-control colors. Word highlights
    // have their own opacity, independent of staging.
    let diff = DiffPalette {
        added_line: blend(background, ADDED, 12, 100),
        added_word: blend(background, 0x2ea048, 0x59, 255),
        deleted_line: blend(background, DELETED, 12, 100),
        deleted_word: blend(background, 0x78081b, 0xcc, 255),
        selected_deleted_line: selection,
    };
    diff.apply(styles, rgb(ADDED), rgb(DELETED));
    apply_hunk_markers(styles, rgb(ADDED), rgb(DELETED));
    apply_backgrounds(
        styles,
        &[
            ("diff.added.staged", blend(background, ADDED, 6, 100)),
            ("diff.deleted.staged", blend(background, DELETED, 6, 100)),
            ("diff.added.word.staged", diff.added_word),
            ("diff.deleted.word.staged", diff.deleted_word),
        ],
    );
    apply_styles(
        styles,
        &[
            (
                "added.marker.staged",
                blend(background, ADDED, 30, 100),
                None,
                &[],
            ),
            (
                "deleted.marker.staged",
                blend(background, DELETED, 30, 100),
                None,
                &[],
            ),
        ],
    );
}
