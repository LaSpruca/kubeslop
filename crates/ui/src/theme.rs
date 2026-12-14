//! Colours and type, in one place.

use gpui::{Hsla, Rgba, rgb};
use services_api::Tone;

pub const SANS: &str = "IBM Plex Sans";
pub const MONO: &str = "Lilex";

macro_rules! colors {
    ($($name:ident = $value:literal;)*) => {
        $(pub fn $name() -> Hsla { Hsla::from(Rgba::from(rgb($value))) })*
    };
}

colors! {
    background = 0x15171c;
    panel = 0x1b1e25;
    raised = 0x22262e;
    border = 0x2b3039;
    row_border = 0x20242b;
    text = 0xd7dae0;
    muted = 0x8b93a1;
    faint = 0x646c7a;
    accent = 0x5aa9f7;
    on_accent = 0x0c1420;
    good = 0x56c288;
    warning = 0xe5b45a;
    error = 0xec6a6a;
    selected = 0x243247;
    hover = 0x20242c;
    track = 0x30353f;
    folder = 0x7f9cc0;
    chart_used = 0x3987e5;
    chart_requested = 0x199e70;
    chart_limit = 0xd95926;
}

pub fn tone(tone: Tone) -> Hsla {
    match tone {
        Tone::Error => error(),
        Tone::Warning => warning(),
        Tone::Neutral => muted(),
        Tone::Good => good(),
    }
}
