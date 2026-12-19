//! Maps lines of the buffer to rows on screen.
//!
//! Two layers, each unaware of the other: [`FoldMap`] decides which lines are hidden, and
//! [`WrapMap`] how many rows each line takes. [`DisplayMap`] combines them.

mod fold_map;
mod wrap_map;

use std::ops::Range;

use crate::buffer::{Buffer, Edit, Point};
use fold_map::FoldMap;
pub use fold_map::{foldable_range, is_foldable};
use wrap_map::WrapMap;

/// A row on screen: one line of the buffer, or part of one when it wraps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayRow {
    pub buffer_row: usize,
    /// Byte columns within the line.
    pub columns: Range<usize>,
    /// Whether this is the first row of its line, the one that carries the line number.
    pub first: bool,
    pub last: bool,
}

#[derive(Debug)]
pub struct DisplayMap {
    folds: FoldMap,
    wraps: WrapMap,
    /// For each line, the display row it starts on. Hidden lines share the row of the next
    /// visible one. The final entry is the total.
    starts: Vec<usize>,
}

impl DisplayMap {
    pub fn new(buffer: &Buffer, wrap_columns: Option<usize>) -> Self {
        let mut map = Self {
            folds: FoldMap::default(),
            wraps: WrapMap::new(buffer, wrap_columns),
            starts: Vec::new(),
        };
        map.sync();
        map
    }

    pub fn edit(&mut self, buffer: &Buffer, edit: &Edit) {
        self.folds.edit(edit);
        self.wraps.edit(buffer, edit);
        self.sync();
    }

    /// Applies several edits at once, as undo does, when `buffer` already reflects all of them.
    pub fn edit_all(&mut self, buffer: &Buffer, edits: &[Edit]) {
        for edit in edits {
            self.folds.edit(edit);
        }
        self.wraps.rebuild(buffer);
        self.sync();
    }

    /// Returns whether anything moved.
    pub fn set_wrap_columns(&mut self, buffer: &Buffer, columns: Option<usize>) -> bool {
        let changed = self.wraps.set_columns(buffer, columns);
        if changed {
            self.sync();
        }
        changed
    }

    pub fn fold(&mut self, rows: Range<usize>) {
        self.folds.insert(rows);
        self.sync();
    }

    pub fn unfold(&mut self, row: usize) {
        self.folds.remove(row);
        self.sync();
    }

    pub fn unfold_all(&mut self) {
        self.folds.clear();
        self.sync();
    }

    /// Opens every fold that hides `row`.
    pub fn reveal(&mut self, row: usize) -> bool {
        let revealed = self.folds.reveal(row);
        if revealed {
            self.sync();
        }
        revealed
    }

    pub fn is_folded(&self, row: usize) -> bool {
        self.folds.starts_at(row)
    }

    pub fn is_hidden(&self, row: usize) -> bool {
        self.folds.hides(row)
    }

    pub fn row_count(&self) -> usize {
        self.starts.last().copied().unwrap_or(0)
    }

    fn sync(&mut self) {
        self.starts.clear();
        self.starts.reserve(self.wraps.len() + 1);
        let mut hidden = self.folds.hidden_ranges().peekable();
        let mut total = 0;
        for row in 0..self.wraps.len() {
            self.starts.push(total);
            while hidden.peek().is_some_and(|range| range.end <= row) {
                hidden.next();
            }
            if !hidden.peek().is_some_and(|range| range.contains(&row)) {
                total += self.wraps.breaks(row).len() + 1;
            }
        }
        self.starts.push(total);
    }

    pub fn display_row(&self, buffer: &Buffer, index: usize) -> DisplayRow {
        let index = index.min(self.row_count().saturating_sub(1));
        // The last line starting at or before `index` is the visible one.
        let buffer_row = self
            .starts
            .partition_point(|start| *start <= index)
            .saturating_sub(1);
        let buffer_row = buffer_row.min(buffer.row_count() - 1);
        let breaks = self.wraps.breaks(buffer_row);
        let part = index - self.starts[buffer_row];
        let start = if part == 0 { 0 } else { breaks[part - 1] };
        let end = breaks
            .get(part)
            .copied()
            .unwrap_or_else(|| buffer.row_len(buffer_row));
        DisplayRow {
            buffer_row,
            columns: start..end,
            first: part == 0,
            last: part == breaks.len(),
        }
    }

    /// The display row showing `point`. A point inside a fold maps to the fold's first line.
    pub fn row_for_point(&self, point: Point) -> usize {
        let row = match self.folds.header_of(point.row) {
            Some(header) => return self.starts[header],
            None => point.row.min(self.wraps.len() - 1),
        };
        let part = self
            .wraps
            .breaks(row)
            .partition_point(|column| *column <= point.column);
        self.starts[row] + part
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::Selection;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    fn rows(map: &DisplayMap, buffer: &Buffer) -> Vec<String> {
        (0..map.row_count())
            .map(|index| {
                let row = map.display_row(buffer, index);
                buffer.row_text(row.buffer_row)[row.columns].to_string()
            })
            .collect()
    }

    #[test]
    fn folds_hide_lines_below_the_first() {
        let buffer = Buffer::new("a:\n  b: 1\n  c: 2\nd: 3");
        let mut map = DisplayMap::new(&buffer, None);
        map.fold(0..2);
        assert_eq!(rows(&map, &buffer), ["a:", "d: 3"]);
        assert_eq!(map.row_for_point(Point::new(2, 3)), 0);
        assert_eq!(map.row_for_point(Point::new(3, 0)), 1);
        assert!(map.reveal(1));
        assert_eq!(map.row_count(), 4);
    }

    #[test]
    fn wraps_at_spaces_when_it_can() {
        let buffer = Buffer::new("one two three\nabcdefghijkl");
        let map = DisplayMap::new(&buffer, Some(8));
        assert_eq!(
            rows(&map, &buffer),
            ["one two ", "three", "abcdefgh", "ijkl"]
        );
        assert_eq!(map.row_for_point(Point::new(0, 8)), 1);
        assert_eq!(map.row_for_point(Point::new(1, 7)), 2);
    }

    #[test]
    fn incremental_updates_match_a_rebuild() {
        for seed in 0..60 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut buffer = Buffer::new("a:\n  b: 1\n  c: some longer text here\nd: 3\n");
            let mut map = DisplayMap::new(&buffer, Some(10));
            map.fold(0..2);
            for _ in 0..30 {
                let start = rng.random_range(0..=buffer.len());
                let end = rng.random_range(start..=buffer.len().min(start + 9));
                let text = ["", "x", "\n", "y: long long\nz", "\n\n"][rng.random_range(0..5)];
                let caret = Selection::caret(start);
                let edit = buffer.edit(start..end, text, caret, caret, false);
                map.edit(&buffer, &edit);
                let mut unfolded = DisplayMap::new(&buffer, Some(10));
                unfolded.folds = map.folds.clone();
                unfolded.sync();
                assert_eq!(rows(&map, &buffer), rows(&unfolded, &buffer));
                for offset in 0..=buffer.len() {
                    assert!(map.row_for_point(buffer.point(offset)) < map.row_count());
                }
            }
            map.unfold_all();
            assert_eq!(
                rows(&map, &buffer).concat(),
                buffer.text().to_string().replace('\n', "")
            );
        }
    }
}
