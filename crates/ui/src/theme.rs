//! Colours and type, in one place.

use std::cell::Cell;

use gpui::{Hsla, Rgba, rgb};
use serde::{Deserialize, Serialize};
use services_api::Tone;

pub const SANS: &str = "IBM Plex Sans";
pub const MONO: &str = "Lilex";

/// Which colours the person chose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    /// Light or dark as the operating system or browser is.
    #[default]
    System,
    Dark,
    Light,
}

thread_local! {
    // The interface is drawn on one thread, and each test has its own.
    static LIGHT: Cell<bool> = const { Cell::new(false) };
}

pub fn is_light() -> bool {
    LIGHT.with(Cell::get)
}

/// Answers whether that changed anything, so what keeps colours of its own can take the new ones.
pub fn set_light(light: bool) -> bool {
    LIGHT.with(|current| current.replace(light) != light)
}

macro_rules! colors {
    ($($name:ident = $dark:literal, $light:literal;)*) => {
        $(pub fn $name() -> Hsla {
            Hsla::from(Rgba::from(rgb(if is_light() { $light } else { $dark })))
        })*
    };
}

colors! {
    background = 0x15171c, 0xfbfbfc;
    panel = 0x1b1e25, 0xf2f3f6;
    raised = 0x22262e, 0xe8eaef;
    border = 0x2b3039, 0xd7dbe2;
    row_border = 0x20242b, 0xeceef2;
    text = 0xd7dae0, 0x1f2329;
    muted = 0x8b93a1, 0x5b6472;
    faint = 0x646c7a, 0x8a919d;
    accent = 0x5aa9f7, 0x1f6fd1;
    on_accent = 0x0c1420, 0xffffff;
    good = 0x56c288, 0x1d8551;
    warning = 0xe5b45a, 0xa86f00;
    error = 0xec6a6a, 0xcc3434;
    selected = 0x243247, 0xdbe7f8;
    hover = 0x20242c, 0xebedf1;
    track = 0x30353f, 0xd9dde4;
    folder = 0x7f9cc0, 0x5374a0;
    chart_used = 0x3987e5, 0x2f7ae0;
    chart_requested = 0x199e70, 0x13875f;
    chart_limit = 0xd95926, 0xc94e1c;
}

/// Text on a selected row.
pub fn on_selected() -> Hsla {
    if is_light() { text() } else { gpui::white() }
}

/// Dims what is behind a dialog.
pub fn scrim() -> Hsla {
    gpui::black().opacity(if is_light() { 0.25 } else { 0.4 })
}

pub fn tone(tone: Tone) -> Hsla {
    match tone {
        Tone::Error => error(),
        Tone::Warning => warning(),
        Tone::Neutral => muted(),
        Tone::Good => good(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_stands_out_in_either_theme() {
        // WCAG's relative luminance and contrast ratio.
        fn luminance(color: Hsla) -> f32 {
            let Rgba { r, g, b, .. } = color.to_rgb();
            let linear = |c: f32| {
                if c <= 0.03928 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
        }
        fn contrast(a: Hsla, b: Hsla) -> f32 {
            let (a, b) = (luminance(a), luminance(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        }
        for light in [false, true] {
            set_light(light);
            for ground in [background(), panel()] {
                assert!(contrast(text(), ground) >= 7., "text, light: {light}");
                assert!(contrast(muted(), ground) >= 4.5, "muted, light: {light}");
                assert!(contrast(faint(), ground) >= 2.5, "faint, light: {light}");
            }
            assert!(
                contrast(accent(), background()) >= 3.,
                "accent, light: {light}"
            );
            assert!(
                contrast(on_accent(), accent()) >= 4.5,
                "on accent, light: {light}"
            );
            assert!(
                contrast(on_selected(), selected()) >= 7.,
                "selected, light: {light}"
            );
        }
        set_light(false);
    }

    #[test]
    fn switching_says_whether_it_changed() {
        assert!(!set_light(false));
        assert!(set_light(true));
        assert!(is_light());
        assert!(!set_light(true));
        assert!(set_light(false));
    }
}
