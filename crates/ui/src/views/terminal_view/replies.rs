//! Programs ask the terminal questions and wait for the answers on their input. Without replies
//! some of them stall (fish 4 waits for the device attributes) or guess wrongly about what the
//! terminal can do.

use gpui::{Hsla, Rgba};
use vt100::{Callbacks, MouseProtocolEncoding, MouseProtocolMode, Screen};

use crate::theme;

/// Collects the answers while the parser runs; the view sends them to the program afterwards.
#[derive(Default)]
pub struct Replies {
    pending: Vec<u8>,
}

impl Replies {
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    fn reply(&mut self, text: &str) {
        self.pending.extend_from_slice(text.as_bytes());
    }
}

impl Callbacks for Replies {
    fn unhandled_csi(
        &mut self,
        screen: &mut Screen,
        first: Option<u8>,
        second: Option<u8>,
        params: &[&[u16]],
        last: char,
    ) {
        let param = |index: usize| {
            params
                .get(index)
                .and_then(|values| values.first())
                .copied()
                .unwrap_or(0)
        };
        let (row, column) = screen.cursor_position();
        match (first, second, last) {
            (None, None, 'n') if param(0) == 5 => self.reply("\x1b[0n"),
            (None, None, 'n') if param(0) == 6 => {
                self.reply(&format!("\x1b[{};{}R", row + 1, column + 1))
            }
            (Some(b'?'), None, 'n') if param(0) == 6 => {
                self.reply(&format!("\x1b[?{};{}R", row + 1, column + 1))
            }
            // A VT220 with colour, which is what most programs check for.
            (None, None, 'c') if param(0) == 0 => self.reply("\x1b[?62;22c"),
            (Some(b'>'), None, 'c') if param(0) == 0 => self.reply("\x1b[>1;10;0c"),
            (Some(b'>'), None, 'q') => self.reply(concat!(
                "\x1bP>|kubeslop ",
                env!("CARGO_PKG_VERSION"),
                "\x1b\\"
            )),
            (None, None, 't') if param(0) == 18 => {
                let (rows, columns) = screen.size();
                self.reply(&format!("\x1b[8;{rows};{columns}t"))
            }
            (Some(b'?'), Some(b'$'), 'p') => {
                let mode = param(0);
                let state = match mode_state(screen, mode) {
                    Some(true) => 1,
                    Some(false) => 2,
                    None => 0,
                };
                self.reply(&format!("\x1b[?{mode};{state}$y"))
            }
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _: &mut Screen, params: &[&[u8]]) {
        let color = match params {
            [b"10", b"?"] => theme::text(),
            [b"11", b"?"] => theme::background(),
            [b"12", b"?"] => theme::text(),
            _ => return,
        };
        let number = String::from_utf8_lossy(params[0]);
        self.reply(&format!("\x1b]{number};{}\x1b\\", x_color(color)));
    }
}

/// Whether a private mode is on, for the modes this terminal knows; `None` for the rest.
fn mode_state(screen: &Screen, mode: u16) -> Option<bool> {
    let mouse = screen.mouse_protocol_mode();
    Some(match mode {
        1 => screen.application_cursor(),
        25 => !screen.hide_cursor(),
        47 | 1047 | 1049 => screen.alternate_screen(),
        66 => screen.application_keypad(),
        1000 => mouse == MouseProtocolMode::PressRelease,
        1002 => mouse == MouseProtocolMode::ButtonMotion,
        1003 => mouse == MouseProtocolMode::AnyMotion,
        1006 => screen.mouse_protocol_encoding() == MouseProtocolEncoding::Sgr,
        2004 => screen.bracketed_paste(),
        _ => return None,
    })
}

/// The `rgb:rrrr/gggg/bbbb` form xterm answers colour queries with.
fn x_color(color: Hsla) -> String {
    let Rgba { r, g, b, .. } = color.to_rgb();
    let channel = |value: f32| (value.clamp(0., 1.) * 65535.).round() as u16;
    format!(
        "rgb:{:04x}/{:04x}/{:04x}",
        channel(r),
        channel(g),
        channel(b)
    )
}

#[cfg(test)]
mod tests {
    use vt100::Parser;

    use super::*;

    fn answer(parser: &mut Parser<Replies>, bytes: &str) -> String {
        parser.process(bytes.as_bytes());
        String::from_utf8(parser.callbacks_mut().take()).unwrap()
    }

    #[test]
    fn answers_what_programs_ask() {
        let mut parser = Parser::new_with_callbacks(24, 80, 0, Replies::default());
        parser.process(b"\x1b[5;10H");
        assert_eq!(answer(&mut parser, "\x1b[6n"), "\x1b[5;10R");
        assert_eq!(answer(&mut parser, "\x1b[5n"), "\x1b[0n");
        assert_eq!(answer(&mut parser, "\x1b[c"), "\x1b[?62;22c");
        assert_eq!(answer(&mut parser, "\x1b[>c"), "\x1b[>1;10;0c");
        assert_eq!(answer(&mut parser, "\x1b[18t"), "\x1b[8;24;80t");
        assert_eq!(
            answer(&mut parser, "\x1b]11;?\x1b\\"),
            "\x1b]11;rgb:1515/1717/1c1c\x1b\\"
        );
        assert!(answer(&mut parser, "\x1b[>q").starts_with("\x1bP>|kubeslop "));
    }

    #[test]
    fn says_which_modes_are_on() {
        let mut parser = Parser::new_with_callbacks(24, 80, 0, Replies::default());
        assert_eq!(answer(&mut parser, "\x1b[?2004$p"), "\x1b[?2004;2$y");
        parser.process(b"\x1b[?2004h");
        assert_eq!(answer(&mut parser, "\x1b[?2004$p"), "\x1b[?2004;1$y");
        assert_eq!(
            answer(&mut parser, "\x1b[?2026$p"),
            "\x1b[?2026;0$y",
            "synchronised output is not something it knows"
        );
    }

    #[test]
    fn says_nothing_to_ordinary_output() {
        let mut parser = Parser::new_with_callbacks(24, 80, 0, Replies::default());
        assert_eq!(answer(&mut parser, "hello \x1b[1mworld\x1b[0m\r\n"), "");
    }
}
