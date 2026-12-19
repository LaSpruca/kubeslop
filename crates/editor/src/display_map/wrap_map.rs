use crate::buffer::{Buffer, Edit};

/// Where each line breaks to fit the available width, counted in character cells. The editor
/// uses a monospaced font, so this needs no text measurement.
#[derive(Debug)]
pub struct WrapMap {
    columns: Option<usize>,
    /// Byte columns at which each line continues on another row.
    breaks: Vec<Box<[usize]>>,
}

impl WrapMap {
    pub fn new(buffer: &Buffer, columns: Option<usize>) -> Self {
        let mut map = Self {
            columns,
            breaks: Vec::new(),
        };
        map.rebuild(buffer);
        map
    }

    pub fn len(&self) -> usize {
        self.breaks.len()
    }

    pub fn breaks(&self, row: usize) -> &[usize] {
        &self.breaks[row]
    }

    pub fn set_columns(&mut self, buffer: &Buffer, columns: Option<usize>) -> bool {
        if self.columns == columns {
            return false;
        }
        self.columns = columns;
        self.rebuild(buffer);
        true
    }

    pub fn rebuild(&mut self, buffer: &Buffer) {
        self.breaks = (0..buffer.row_count())
            .map(|row| self.wrap(buffer, row))
            .collect();
    }

    pub fn edit(&mut self, buffer: &Buffer, edit: &Edit) {
        let replaced = edit.start_point.row..edit.old_end_point.row + 1;
        let lines: Vec<_> = (edit.start_point.row..edit.new_end_point.row + 1)
            .map(|row| self.wrap(buffer, row))
            .collect();
        self.breaks.splice(replaced, lines);
    }

    fn wrap(&self, buffer: &Buffer, row: usize) -> Box<[usize]> {
        let Some(columns) = self.columns.filter(|columns| *columns > 0) else {
            return Box::default();
        };
        if buffer.row_len(row) <= columns {
            return Box::default();
        }
        let line = buffer.row_text(row);
        let mut breaks = Vec::new();
        let mut width = 0;
        let mut last_space = None;
        let mut width_at_space = 0;
        for (index, character) in line.char_indices() {
            let cells = if character.is_ascii() {
                1
            } else {
                wide_cells(character)
            };
            if width + cells > columns {
                match last_space.take() {
                    Some(space) if space < index => {
                        breaks.push(space);
                        width -= width_at_space;
                    }
                    _ => {
                        breaks.push(index);
                        width = 0;
                    }
                }
            }
            width += cells;
            if character == ' ' {
                last_space = Some(index + 1);
                width_at_space = width;
            }
        }
        breaks.into()
    }
}

/// Approximate: East Asian text and emoji are usually two cells wide.
fn wide_cells(character: char) -> usize {
    match character as u32 {
        // At most this wide, depending on where the tab stop falls.
        0x09 => crate::language::TAB_WIDTH,
        0x300..=0x36f | 0x200b..=0x200f | 0xfe00..=0xfe0f => 0,
        0x1100..=0x115f | 0x2e80..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff => 2,
        0xfe30..=0xfe6f | 0xff00..=0xff60 | 0x1f300..=0x1faff | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}
