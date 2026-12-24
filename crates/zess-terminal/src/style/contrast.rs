use std::collections::HashMap;

use perceive_color::{Color, Oklch, apca::apca_contrast};
use zess_ui::{StyleColor, TextStyle};

type Rgb = (u8, u8, u8);

#[derive(Default)]
pub(crate) struct DiffContrast {
    foregrounds: HashMap<(Rgb, Rgb), StyleColor>,
}

impl DiffContrast {
    pub(crate) fn apply(&mut self, style: &mut TextStyle) {
        let rgb = |color| match color {
            Some(StyleColor::Rgb { red, green, blue }) => Some((red, green, blue)),
            _ => None,
        };
        let (Some(text), Some(background)) = (rgb(style.foreground), rgb(style.background)) else {
            return;
        };
        style.foreground = Some(
            *self
                .foregrounds
                .entry((text, background))
                .or_insert_with(|| {
                    let (red, green, blue) = readable_foreground(text, background);
                    StyleColor::Rgb { red, green, blue }
                }),
        );
    }
}

fn readable_foreground(text: Rgb, background: Rgb) -> Rgb {
    const BOOST_BELOW: f64 = 45.0;
    let color = |(red, green, blue)| Color::from_srgb8(red, green, blue);
    let background = color(background);
    let foreground = color(text);
    let contrast = apca_contrast(foreground, background);
    if contrast.abs() >= BOOST_BELOW {
        return text;
    }

    // Closing only half the gap keeps muted comments distinct from identifiers.
    let desired = f64::midpoint(contrast.abs(), BOOST_BELOW);
    let dark = apca_contrast(Color::BLACK, background);
    let light = -apca_contrast(Color::WHITE, background);
    let dark_text = if contrast != 0.0 && dark.min(light) >= desired {
        contrast > 0.0
    } else {
        dark > light
    };
    let (mut target, mut best) = if dark_text {
        (0.0, Color::BLACK.to_srgb8())
    } else {
        (1.0, Color::WHITE.to_srgb8())
    };

    let original = foreground.to_oklch();
    let mut insufficient = original.l;
    // Vary only OKLCH lightness and check the actual 8-bit color after rounding.
    for _ in 0..10 {
        let l = f64::midpoint(insufficient, target);
        let candidate = Color::from_oklch(Oklch { l, ..original }).to_srgb8();
        if apca_contrast(color(candidate), background).abs() >= desired {
            best = candidate;
            target = l;
        } else {
            insufficient = l;
        }
    }
    best
}
