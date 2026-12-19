//! The terminal core built on the `vt100` crate: pure Rust, no rewrapping on resize.

use super::{Cell, replies::Replies};
use crate::ansi::resolve;

pub struct Emulator {
    parser: vt100::Parser<Replies>,
}

impl Emulator {
    pub fn new(rows: u16, columns: u16, scrollback: usize) -> Self {
        Self {
            parser: vt100::Parser::new_with_callbacks(
                rows,
                columns,
                scrollback,
                Replies::default(),
            ),
        }
    }

    /// Colours are looked up as the screen is drawn, so there is nothing to change.
    pub fn recolor(&mut self) {}

    /// Takes the program's output, and gives back what the terminal answers it.
    pub fn process(&mut self, data: &[u8]) -> Vec<u8> {
        self.parser.process(data);
        self.parser.callbacks_mut().take()
    }

    /// Rows, then columns.
    pub fn size(&self) -> (u16, u16) {
        self.parser.screen().size()
    }

    pub fn resize(&mut self, rows: u16, columns: u16, _cell_width: u32, _cell_height: u32) {
        self.parser.screen_mut().set_size(rows, columns);
    }

    /// Where the cursor is, when the program has not hidden it.
    pub fn cursor(&self) -> Option<(u16, u16)> {
        let screen = self.parser.screen();
        (!screen.hide_cursor()).then(|| screen.cursor_position())
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }

    pub fn application_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
    }

    pub fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    /// Shows the screen as it was this many lines ago, as far as the scrollback goes, and says
    /// how far that was.
    pub fn scroll_back(&mut self, lines: usize) -> usize {
        self.parser.screen_mut().set_scrollback(lines);
        self.parser.screen().scrollback()
    }

    /// The text between two cells on screen, the end cell left out.
    pub fn text_between(&self, start: (u16, u16), end: (u16, u16)) -> String {
        self.parser
            .screen()
            .contents_between(start.0, start.1, end.0, end.1)
    }

    /// Each cell on screen, row by row, leaving out the second half of wide characters.
    pub fn for_each_cell(&mut self, mut each: impl FnMut(u16, u16, &Cell<'_>)) {
        let screen = self.parser.screen();
        let (rows, columns) = screen.size();
        for row in 0..rows {
            for column in 0..columns {
                let Some(cell) = screen.cell(row, column) else {
                    break;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                each(
                    row,
                    column,
                    &Cell {
                        text: if cell.has_contents() {
                            cell.contents()
                        } else {
                            " "
                        },
                        color: resolve(cell.fgcolor()),
                        background: resolve(cell.bgcolor()),
                        bold: cell.bold(),
                        italic: cell.italic(),
                        faint: cell.dim(),
                        inverse: cell.inverse(),
                        underline: cell.underline(),
                        strikethrough: false,
                    },
                );
            }
        }
    }

    #[cfg(test)]
    pub fn contents(&self) -> String {
        self.parser.screen().contents()
    }
}
