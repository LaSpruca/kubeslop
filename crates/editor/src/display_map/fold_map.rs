use std::{collections::BTreeMap, ops::Range};

use crate::buffer::{Buffer, Edit};

/// Folded ranges, keyed by the line that stays visible. Each maps to the last line it hides.
#[derive(Clone, Debug, Default)]
pub struct FoldMap {
    folds: BTreeMap<usize, usize>,
}

impl FoldMap {
    /// Folds lines `rows.start + 1..=rows.end` under `rows.start`.
    pub fn insert(&mut self, rows: Range<usize>) {
        if rows.end > rows.start {
            self.folds.insert(rows.start, rows.end);
        }
    }

    pub fn remove(&mut self, row: usize) {
        self.folds.remove(&row);
    }

    pub fn clear(&mut self) {
        self.folds.clear();
    }

    pub fn starts_at(&self, row: usize) -> bool {
        self.folds.contains_key(&row)
    }

    pub fn hides(&self, row: usize) -> bool {
        self.header_of(row).is_some()
    }

    /// The outermost fold line that stands in for a hidden line.
    pub fn header_of(&self, row: usize) -> Option<usize> {
        self.folds
            .range(..row)
            .find(|(_, end)| **end >= row)
            .map(|(start, _)| *start)
    }

    pub fn reveal(&mut self, row: usize) -> bool {
        let count = self.folds.len();
        self.folds
            .retain(|start, end| !(*start < row && *end >= row));
        self.folds.len() != count
    }

    /// Hidden lines, as merged half-open ranges in order.
    pub fn hidden_ranges(&self) -> impl Iterator<Item = Range<usize>> {
        let mut merged: Vec<Range<usize>> = Vec::new();
        for (start, end) in &self.folds {
            match merged.last_mut() {
                Some(last) if *start < last.end => last.end = last.end.max(end + 1),
                _ => merged.push(start + 1..end + 1),
            }
        }
        merged.into_iter()
    }

    /// Keeps folds attached to their lines. A change that reaches into hidden text opens the
    /// fold, so no edit goes unseen.
    pub fn edit(&mut self, edit: &Edit) {
        let (first, last) = (edit.start_point.row, edit.old_end_point.row);
        let added = edit.new_end_point.row;
        self.folds = std::mem::take(&mut self.folds)
            .into_iter()
            .filter_map(|(start, end)| {
                if end < first || (start == last && first == last && added == first) {
                    Some((start, end))
                } else if start > last || (start == last && edit.old_end_point.column == 0) {
                    Some((start - last + added, end - last + added))
                } else {
                    None
                }
            })
            .collect();
    }
}

/// The lines that fold under `row`, judged by indentation.
pub fn foldable_range(buffer: &Buffer, row: usize) -> Option<Range<usize>> {
    let (indent, is_item) = indent_of(&buffer.row_text(row))?;
    let mut last = None;
    for next in row + 1..buffer.row_count() {
        let Some((next_indent, next_is_item)) = indent_of(&buffer.row_text(next)) else {
            continue;
        };
        // YAML lets a list sit at the same indentation as the key that holds it.
        let inside = next_indent > indent || (next_indent == indent && next_is_item && !is_item);
        if !inside {
            break;
        }
        last = Some(next);
    }
    last.map(|last| row..last)
}

/// Whether anything folds under `row`: the same answer as [`foldable_range`], from the next line
/// with text alone rather than the whole block, so it is cheap enough for every visible row.
pub fn is_foldable(buffer: &Buffer, row: usize) -> bool {
    let Some((indent, is_item)) = indent_of(&buffer.row_text(row)) else {
        return false;
    };
    (row + 1..buffer.row_count())
        .find_map(|next| indent_of(&buffer.row_text(next)))
        .is_some_and(|(next_indent, next_is_item)| {
            next_indent > indent || (next_indent == indent && next_is_item && !is_item)
        })
}

fn indent_of(line: &str) -> Option<(usize, bool)> {
    let trimmed = line.trim_start_matches(' ');
    (!trimmed.trim().is_empty()).then(|| {
        (
            line.len() - trimmed.len(),
            trimmed == "-" || trimmed.starts_with("- "),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_yaml_blocks() {
        let buffer =
            Buffer::new("spec:\n  ports:\n  - a: 1\n    b: 2\n\n  - c: 3\n  x: 1\nkind: A\n");
        assert_eq!(foldable_range(&buffer, 0), Some(0..6));
        assert_eq!(foldable_range(&buffer, 1), Some(1..5));
        assert_eq!(foldable_range(&buffer, 2), Some(2..3));
        assert_eq!(foldable_range(&buffer, 4), None);
        assert_eq!(foldable_range(&buffer, 7), None);
        for row in 0..buffer.row_count() {
            assert_eq!(
                is_foldable(&buffer, row),
                foldable_range(&buffer, row).is_some()
            );
        }
    }
}
