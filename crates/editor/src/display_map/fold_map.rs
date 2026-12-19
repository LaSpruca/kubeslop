use std::{collections::BTreeMap, ops::Range};

use crate::{
    Language,
    buffer::{Buffer, Edit},
    language::TAB_WIDTH,
};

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

/// The lines that fold under `row`: those indented further, or for languages with sections,
/// everything up to the next `[section]`.
pub fn foldable_range(buffer: &Buffer, row: usize, language: Language) -> Option<Range<usize>> {
    let line = buffer.row_text(row);
    if language.has_sections() && is_section(&line) {
        let mut last = None;
        for next in row + 1..buffer.row_count() {
            let text = buffer.row_text(next);
            if is_section(&text) {
                break;
            }
            if !text.trim().is_empty() {
                last = Some(next);
            }
        }
        return last.map(|last| row..last);
    }
    if language == Language::Apache && opens_tag(&line) {
        let mut last = None;
        for next in row + 1..buffer.row_count() {
            let text = buffer.row_text(next);
            if text.trim_start().starts_with("</") {
                break;
            }
            if !text.trim().is_empty() {
                last = Some(next);
            }
        }
        return last.map(|last| row..last);
    }
    let (indent, is_item) = indent_of(&line, language)?;
    let mut last = None;
    for next in row + 1..buffer.row_count() {
        let Some((next_indent, next_is_item)) = indent_of(&buffer.row_text(next), language) else {
            continue;
        };
        if !inside((indent, is_item), (next_indent, next_is_item)) {
            break;
        }
        last = Some(next);
    }
    last.map(|last| row..last)
}

/// Whether anything folds under `row`: the same answer as [`foldable_range`], from the next line
/// with text alone rather than the whole block, so it is cheap enough for every visible row.
pub fn is_foldable(buffer: &Buffer, row: usize, language: Language) -> bool {
    let line = buffer.row_text(row);
    let next = || {
        (row + 1..buffer.row_count())
            .map(|next| buffer.row_text(next))
            .find(|text| !text.trim().is_empty())
    };
    if language.has_sections() && is_section(&line) {
        return next().is_some_and(|text| !is_section(&text));
    }
    if language == Language::Apache && opens_tag(&line) {
        return next().is_some_and(|text| !text.trim_start().starts_with("</"));
    }
    let Some(header) = indent_of(&line, language) else {
        return false;
    };
    next()
        .and_then(|text| indent_of(&text, language))
        .is_some_and(|next| inside(header, next))
}

/// Whether a line belongs inside the block that another one starts. YAML lets a list sit at the
/// same indentation as the key that holds it.
fn inside((indent, is_item): (usize, bool), (next_indent, next_is_item): (usize, bool)) -> bool {
    next_indent > indent || (next_indent == indent && next_is_item && !is_item)
}

/// An Apache `<Section>` tag, which groups the lines up to its `</Section>`. Nested sections end
/// with their own closing tag first, so the first one found closes the block only when nothing
/// opens in between; that is near enough for folding, which never hides a closing tag.
fn opens_tag(line: &str) -> bool {
    let line = line.trim();
    line.starts_with('<') && !line.starts_with("</") && line.ends_with('>')
}

/// A `[section]` or `[[table]]` header, which only counts at the start of a line.
fn is_section(line: &str) -> bool {
    let line = line.trim_end();
    line.starts_with('[') && line.ends_with(']')
}

/// How far a line is indented, with tabs reaching the next tab stop, and whether it is a YAML list
/// item. Blank lines have no indentation of their own.
fn indent_of(line: &str, language: Language) -> Option<(usize, bool)> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    if trimmed.trim().is_empty() {
        return None;
    }
    let width = line[..line.len() - trimmed.len()]
        .chars()
        .fold(0, |width, character| match character {
            '\t' => (width / TAB_WIDTH + 1) * TAB_WIDTH,
            _ => width + 1,
        });
    let is_item = language == Language::Yaml && (trimmed == "-" || trimmed.starts_with("- "));
    Some((width, is_item))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_yaml_blocks() {
        let buffer =
            Buffer::new("spec:\n  ports:\n  - a: 1\n    b: 2\n\n  - c: 3\n  x: 1\nkind: A\n");
        let yaml = |row| foldable_range(&buffer, row, Language::Yaml);
        assert_eq!(yaml(0), Some(0..6));
        assert_eq!(yaml(1), Some(1..5));
        assert_eq!(yaml(2), Some(2..3));
        assert_eq!(yaml(4), None);
        assert_eq!(yaml(7), None);
        agrees(&buffer, Language::Yaml);
    }

    /// The cheap check must say the same as the full one on every line.
    fn agrees(buffer: &Buffer, language: Language) {
        for row in 0..buffer.row_count() {
            assert_eq!(
                is_foldable(buffer, row, language),
                foldable_range(buffer, row, language).is_some(),
                "line {row} in {language:?}"
            );
        }
    }

    #[test]
    fn lists_only_nest_under_keys_in_yaml() {
        let buffer = Buffer::new("a\n- b\n");
        assert_eq!(foldable_range(&buffer, 0, Language::Yaml), Some(0..1));
        assert_eq!(foldable_range(&buffer, 0, Language::Shell), None);
    }

    #[test]
    fn tabs_indent_to_the_next_stop() {
        let buffer =
            Buffer::new("server {\n\tlisten 80;\n\tlocation / {\n\t\troot /srv;\n\t}\n}\n");
        let nginx = |row| foldable_range(&buffer, row, Language::Nginx);
        assert_eq!(nginx(0), Some(0..4));
        assert_eq!(nginx(2), Some(2..3));
        assert_eq!(nginx(5), None);
        agrees(&buffer, Language::Nginx);
    }

    #[test]
    fn apache_sections_fold_up_to_their_end() {
        let buffer = Buffer::new(
            "<IfModule a>\nRewriteEngine On\n\nRewriteRule ^ - [L]\n</IfModule>\n<Files x>\n</Files>\n",
        );
        let apache = |row| foldable_range(&buffer, row, Language::Apache);
        assert_eq!(apache(0), Some(0..3));
        assert_eq!(apache(5), None, "nothing inside");
        agrees(&buffer, Language::Apache);
    }

    #[test]
    fn sections_fold_up_to_the_next() {
        let buffer = Buffer::new("[a]\nx = 1\n\n[b]\n\n[c]\ny = [\n  1,\n]\n");
        let toml = |row| foldable_range(&buffer, row, Language::Toml);
        assert_eq!(toml(0), Some(0..1));
        assert_eq!(toml(3), None);
        assert_eq!(toml(5), Some(5..8));
        assert_eq!(toml(6), Some(6..7));
        agrees(&buffer, Language::Toml);
        agrees(&buffer, Language::Ini);
    }
}
