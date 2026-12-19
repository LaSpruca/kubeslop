//! The escape codes programs write for terminals: colour and emphasis are kept, the rest, such
//! as cursor movement, is dropped.

use std::ops::Range;

use gpui::{Hsla, rgb};
use unicode_width::UnicodeWidthChar as _;
use vt100::Color;

const TAB: usize = 8;

/// How a stretch of text is drawn, beyond the defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Emphasis {
    /// Kept as written, so a change of theme recolours what was already received.
    pub color: Option<Color>,
    pub background: Option<Color>,
    pub bold: bool,
    pub faint: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    /// In bytes of the text without its escape codes.
    pub range: Range<usize>,
    pub emphasis: Emphasis,
}

/// Takes the escape codes out of `text`, returning how its parts are drawn. Tabs become spaces, so
/// that a place in the text says where it is drawn. Text without either is left alone, which is
/// nearly all of it.
pub fn strip(text: &mut String) -> Vec<Span> {
    if !text.contains(['\x1b', '\r', '\t']) {
        return Vec::new();
    }
    let mut plain = String::with_capacity(text.len());
    let mut spans: Vec<Span> = Vec::new();
    let mut emphasis = Emphasis::default();
    let mut column = 0;
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\x1b' => match characters.next() {
                // Control sequence: parameters, then a final byte from @ to ~.
                Some('[') => {
                    let mut parameters = String::new();
                    let mut last = None;
                    for character in characters.by_ref() {
                        if ('@'..='~').contains(&character) {
                            last = Some(character);
                            break;
                        }
                        parameters.push(character);
                    }
                    if last == Some('m') {
                        apply(&parameters, &mut emphasis);
                    }
                }
                // Operating system command, such as a window title or a link: ends with BEL or
                // ESC \.
                Some(']') => {
                    while let Some(character) = characters.next() {
                        if character == '\x07' {
                            break;
                        }
                        if character == '\x1b' && characters.peek() == Some(&'\\') {
                            characters.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {}
            character => {
                let start = plain.len();
                let width = if character == '\t' {
                    let width = TAB - column % TAB;
                    plain.extend(std::iter::repeat_n(' ', width));
                    width
                } else {
                    plain.push(character);
                    character.width().unwrap_or(0)
                };
                column += width;
                if emphasis != Emphasis::default() {
                    match spans.last_mut() {
                        Some(span) if span.range.end == start && span.emphasis == emphasis => {
                            span.range.end = plain.len();
                        }
                        _ => spans.push(Span {
                            range: start..plain.len(),
                            emphasis,
                        }),
                    }
                }
            }
        }
    }
    *text = plain;
    spans
}

/// Applies "select graphic rendition" parameters, such as `1;31` for bold red.
fn apply(parameters: &str, emphasis: &mut Emphasis) {
    let mut numbers = parameters
        .split([';', ':'])
        .map(|number| number.parse::<u16>().unwrap_or(0));
    // `ESC [ m` means reset, as `ESC [ 0 m` does.
    if parameters.is_empty() {
        *emphasis = Emphasis::default();
        return;
    }
    while let Some(number) = numbers.next() {
        match number {
            0 => *emphasis = Emphasis::default(),
            1 => emphasis.bold = true,
            2 => emphasis.faint = true,
            3 => emphasis.italic = true,
            4 => emphasis.underline = true,
            22 => (emphasis.bold, emphasis.faint) = (false, false),
            23 => emphasis.italic = false,
            24 => emphasis.underline = false,
            30..=37 => emphasis.color = Some(Color::Idx((number - 30) as u8)),
            90..=97 => emphasis.color = Some(Color::Idx((number - 90 + 8) as u8)),
            40..=47 => emphasis.background = Some(Color::Idx((number - 40) as u8)),
            100..=107 => emphasis.background = Some(Color::Idx((number - 100 + 8) as u8)),
            39 => emphasis.color = None,
            49 => emphasis.background = None,
            38 | 48 => {
                let color = match numbers.next() {
                    Some(5) => numbers.next().map(|index| Color::Idx(index as u8)),
                    Some(2) => match (numbers.next(), numbers.next(), numbers.next()) {
                        (Some(red), Some(green), Some(blue)) => {
                            Some(Color::Rgb(red as u8, green as u8, blue as u8))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                if number == 38 {
                    emphasis.color = color;
                } else {
                    emphasis.background = color;
                }
            }
            _ => {}
        }
    }
}

/// The standard 256-colour palette, with the first sixteen matched to the theme.
pub fn resolve(color: Color) -> Option<Hsla> {
    let value = match color {
        Color::Default => return None,
        Color::Rgb(red, green, blue) => {
            u32::from(red) << 16 | u32::from(green) << 8 | u32::from(blue)
        }
        Color::Idx(index) => palette(index),
    };
    Some(Hsla::from(rgb(value)))
}

/// One entry of the 256-colour palette, as `0xrrggbb`. The first sixteen follow the theme.
pub fn palette(index: u8) -> u32 {
    const DARK: [u32; 16] = [
        0x30353f, 0xec6a6a, 0x56c288, 0xe5b45a, 0x5aa9f7, 0xc58af0, 0x56c5c9, 0xc3c8d1, 0x646c7a,
        0xff8f8f, 0x7fdca9, 0xf3cd85, 0x8cc4ff, 0xdaaef8, 0x86dde0, 0xf2f4f8,
    ];
    // Programs write white expecting a dark terminal, so white is a grey that still reads.
    const LIGHT: [u32; 16] = [
        0x2b3039, 0xc8323a, 0x23864f, 0x956800, 0x1f6fd1, 0x8a4fc7, 0x13808a, 0x6f7783, 0x535b68,
        0xdc434a, 0x2a9a5c, 0xb07c00, 0x3a85e4, 0xa064db, 0x1a96a1, 0x8c939f,
    ];
    match index {
        0..16 if crate::theme::is_light() => LIGHT[usize::from(index)],
        0..16 => DARK[usize::from(index)],
        16..232 => {
            let index = u32::from(index) - 16;
            let level = |step: u32| if step == 0 { 0 } else { 55 + step * 40 };
            level(index / 36) << 16 | level(index / 6 % 6) << 8 | level(index % 6)
        }
        _ => (8 + (u32::from(index) - 232) * 10) * 0x01_01_01,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> (String, Vec<Span>) {
        let mut text = text.to_string();
        let spans = strip(&mut text);
        (text, spans)
    }

    #[test]
    fn keeps_colour_and_drops_the_codes() {
        let red = Some(Color::Idx(1));
        let (text, spans) = read("\x1b[1;31mERROR\x1b[0m disk full \x1b[38;5;196mnow\x1b[m");
        assert_eq!(text, "ERROR disk full now");
        assert_eq!(
            spans,
            [
                Span {
                    range: 0..5,
                    emphasis: Emphasis {
                        color: red,
                        bold: true,
                        ..Emphasis::default()
                    },
                },
                Span {
                    range: 16..19,
                    emphasis: Emphasis {
                        color: Some(Color::Idx(196)),
                        ..Emphasis::default()
                    },
                },
            ]
        );
    }

    #[test]
    fn drops_what_cannot_be_shown() {
        let (text, spans) = read("\x1b]0;title\x07a\x1b[2Kb\r\x1b]8;;http://x\x1b\\link");
        assert_eq!(text, "ablink");
        assert!(spans.is_empty());
        // Cut off mid-code, as the end of a chunk of output can be.
        assert_eq!(read("tail\x1b[3").0, "tail");
    }

    #[test]
    fn leaves_plain_text_alone() {
        let (text, spans) = read("plain 100% ünïcode");
        assert_eq!((text.as_str(), spans.len()), ("plain 100% ünïcode", 0));
    }

    #[test]
    fn maps_the_palette() {
        assert_eq!(resolve(Color::Default), None);
        assert_eq!(resolve(Color::Idx(196)), resolve(Color::Rgb(255, 0, 0)));
        assert_eq!(resolve(Color::Idx(255)), resolve(Color::Rgb(238, 238, 238)));
    }
}
