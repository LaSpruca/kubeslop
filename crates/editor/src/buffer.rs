//! The text, and the history needed to undo changes to it.

use std::{
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use ropey::{Rope, RopeSlice};
use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete};
use web_time::Instant;

/// Edits closer together than this undo as one.
const GROUP_INTERVAL: Duration = Duration::from_millis(400);

/// Shared by every buffer, so a version is never seen twice, even after the text is replaced.
static VERSIONS: AtomicUsize = AtomicUsize::new(0);

fn next_version() -> usize {
    VERSIONS.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Point {
    pub row: usize,
    /// In bytes.
    pub column: usize,
}

impl Point {
    pub fn new(row: usize, column: usize) -> Self {
        Self { row, column }
    }
}

/// A selection between two byte offsets. `head` is the end that moves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub tail: usize,
    pub head: usize,
}

impl Selection {
    pub fn caret(offset: usize) -> Self {
        Self {
            tail: offset,
            head: offset,
        }
    }

    pub fn range(&self) -> Range<usize> {
        self.tail.min(self.head)..self.tail.max(self.head)
    }

    pub fn is_empty(&self) -> bool {
        self.tail == self.head
    }
}

/// What one replacement did, in terms both the parser and the display map can consume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub start: usize,
    pub old_end: usize,
    pub new_end: usize,
    pub start_point: Point,
    pub old_end_point: Point,
    pub new_end_point: Point,
}

impl Edit {
    /// Moves an offset from before the edit to the matching place after it.
    pub fn adjust(&self, offset: usize) -> usize {
        if offset <= self.start {
            offset
        } else if offset >= self.old_end {
            offset - self.old_end + self.new_end
        } else {
            self.new_end.min(offset)
        }
    }
}

#[derive(Debug)]
struct Change {
    start: usize,
    removed: String,
    inserted: String,
}

#[derive(Debug)]
struct Transaction {
    changes: Vec<Change>,
    before: Selection,
    after: Selection,
    last_edit: Instant,
    groupable: bool,
}

#[derive(Debug)]
pub struct Buffer {
    text: Rope,
    version: usize,
    undo: Vec<Transaction>,
    redo: Vec<Transaction>,
}

impl Buffer {
    pub fn new(text: &str) -> Self {
        Self {
            text: Rope::from_str(&normalize(text)),
            version: next_version(),
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    pub fn text(&self) -> &Rope {
        &self.text
    }

    /// Changes with every change, undo included. No two buffers share a version, so it can stand
    /// for the text in a cache even when the buffer is replaced.
    pub fn version(&self) -> usize {
        self.version
    }

    pub fn len(&self) -> usize {
        self.text.len_bytes()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn row_count(&self) -> usize {
        self.text.len_lines()
    }

    /// Replaces `range`. `groupable` edits, such as typed characters, undo together when they
    /// follow each other quickly and touch.
    pub fn edit(
        &mut self,
        range: Range<usize>,
        new_text: &str,
        before: Selection,
        after: Selection,
        groupable: bool,
    ) -> Edit {
        let new_text = normalize(new_text);
        let removed = self.slice(range.clone()).to_string();
        let edit = self.replace(range.clone(), &new_text);
        let now = Instant::now();
        let change = Change {
            start: range.start,
            removed,
            inserted: new_text.into_owned(),
        };
        self.redo.clear();
        match self.undo.last_mut() {
            Some(last)
                if groupable
                    && last.groupable
                    && last.after == before
                    && now.duration_since(last.last_edit) < GROUP_INTERVAL =>
            {
                last.changes.push(change);
                last.after = after;
                last.last_edit = now;
            }
            _ => self.undo.push(Transaction {
                changes: vec![change],
                before,
                after,
                last_edit: now,
                groupable,
            }),
        }
        edit
    }

    /// Makes the latest change part of the one before it, so they undo together.
    pub fn merge_last_two(&mut self) {
        if self.undo.len() >= 2
            && let Some(last) = self.undo.pop()
            && let Some(previous) = self.undo.last_mut()
        {
            previous.changes.extend(last.changes);
            previous.after = last.after;
            previous.last_edit = last.last_edit;
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) -> Option<(Vec<Edit>, Selection)> {
        let transaction = self.undo.pop()?;
        let edits = transaction
            .changes
            .iter()
            .rev()
            .map(|change| {
                let range = change.start..change.start + change.inserted.len();
                self.replace(range, &change.removed)
            })
            .collect();
        let selection = transaction.before;
        self.redo.push(transaction);
        Some((edits, selection))
    }

    pub fn redo(&mut self) -> Option<(Vec<Edit>, Selection)> {
        let mut transaction = self.redo.pop()?;
        let edits = transaction
            .changes
            .iter()
            .map(|change| {
                let range = change.start..change.start + change.removed.len();
                self.replace(range, &change.inserted)
            })
            .collect();
        let selection = transaction.after;
        // Typing after a redo starts a new step.
        transaction.groupable = false;
        self.undo.push(transaction);
        Some((edits, selection))
    }

    fn replace(&mut self, range: Range<usize>, new_text: &str) -> Edit {
        let start_point = self.point(range.start);
        let old_end_point = self.point(range.end);
        let chars = self.text.byte_to_char(range.start)..self.text.byte_to_char(range.end);
        let start = chars.start;
        self.text.remove(chars);
        self.text.insert(start, new_text);
        self.version = next_version();
        let new_end = range.start + new_text.len();
        Edit {
            start: range.start,
            old_end: range.end,
            new_end,
            start_point,
            old_end_point,
            new_end_point: self.point(new_end),
        }
    }

    pub fn slice(&self, range: Range<usize>) -> RopeSlice<'_> {
        self.text.byte_slice(range)
    }

    pub fn point(&self, offset: usize) -> Point {
        let row = self.text.byte_to_line(offset);
        Point::new(row, offset - self.text.line_to_byte(row))
    }

    /// The offset of a point, clamped to the end of its line and to a character boundary.
    pub fn offset(&self, point: Point) -> usize {
        if point.row >= self.row_count() {
            return self.len();
        }
        let start = self.text.line_to_byte(point.row);
        self.floor(start + point.column.min(self.row_len(point.row)))
    }

    pub fn row_start(&self, row: usize) -> usize {
        self.text.line_to_byte(row.min(self.row_count()))
    }

    /// The length of a line in bytes, without its line break.
    pub fn row_len(&self, row: usize) -> usize {
        let start = self.text.line_to_byte(row);
        let end = self.text.line_to_byte(row + 1);
        if row + 1 < self.row_count() {
            end - start - 1
        } else {
            end - start
        }
    }

    pub fn row_end(&self, row: usize) -> usize {
        self.row_start(row) + self.row_len(row)
    }

    pub fn row_text(&self, row: usize) -> String {
        let start = self.row_start(row);
        self.slice(start..start + self.row_len(row)).to_string()
    }

    /// The nearest character boundary at or before `offset`.
    pub fn floor(&self, offset: usize) -> usize {
        let offset = offset.min(self.len());
        self.text.char_to_byte(self.text.byte_to_char(offset))
    }

    pub fn previous_grapheme(&self, offset: usize) -> usize {
        self.grapheme_boundary(offset, false).unwrap_or(0)
    }

    pub fn next_grapheme(&self, offset: usize) -> usize {
        self.grapheme_boundary(offset, true).unwrap_or(self.len())
    }

    fn grapheme_boundary(&self, offset: usize, forward: bool) -> Option<usize> {
        let mut cursor = GraphemeCursor::new(offset, self.len(), true);
        if (forward && offset == self.len()) || (!forward && offset == 0) {
            return None;
        }
        let at = if forward { offset } else { offset - 1 };
        let (mut chunk, mut chunk_start, _, _) = self.text.chunk_at_byte(at);
        loop {
            let result = if forward {
                cursor.next_boundary(chunk, chunk_start)
            } else {
                cursor.prev_boundary(chunk, chunk_start)
            };
            match result {
                Ok(boundary) => return boundary,
                Err(GraphemeIncomplete::NextChunk) => {
                    (chunk, chunk_start, _, _) = self.text.chunk_at_byte(chunk_start + chunk.len());
                }
                Err(GraphemeIncomplete::PrevChunk) => {
                    (chunk, chunk_start, _, _) = self.text.chunk_at_byte(chunk_start - 1);
                }
                Err(GraphemeIncomplete::PreContext(end)) => {
                    let (context, context_start, _, _) = self.text.chunk_at_byte(end - 1);
                    cursor.provide_context(&context[..end - context_start], context_start);
                }
                Err(GraphemeIncomplete::InvalidOffset) => return None,
            }
        }
    }

    pub fn previous_word(&self, offset: usize) -> usize {
        let end = self.text.byte_to_char(offset);
        let mut position = end;
        let mut chars = self.text.chars_at(end);
        let mut kind = None;
        while let Some(character) = chars.prev() {
            let next_kind = CharKind::of(character);
            match kind {
                None if next_kind == CharKind::Space => {
                    if character == '\n' && position < end {
                        break;
                    }
                }
                None => kind = Some(next_kind),
                Some(kind) if kind != next_kind => break,
                Some(_) => {}
            }
            position -= 1;
        }
        self.text.char_to_byte(position)
    }

    pub fn next_word(&self, offset: usize) -> usize {
        let start = self.text.byte_to_char(offset);
        let mut position = start;
        let mut kind = None;
        for character in self.text.chars_at(start) {
            let next_kind = CharKind::of(character);
            match kind {
                None if next_kind == CharKind::Space => {
                    if character == '\n' && position > start {
                        break;
                    }
                }
                None => kind = Some(next_kind),
                Some(kind) if kind != next_kind => break,
                Some(_) => {}
            }
            position += 1;
        }
        self.text.char_to_byte(position)
    }

    /// The word, or the run of spaces or punctuation, that contains `offset`.
    pub fn word_range(&self, offset: usize) -> Range<usize> {
        let at = self.text.byte_to_char(offset);
        let kind_after = self
            .text
            .get_char(at)
            .filter(|c| *c != '\n')
            .map(CharKind::of);
        let kind_before = (at > 0)
            .then(|| self.text.char(at - 1))
            .filter(|c| *c != '\n')
            .map(CharKind::of);
        // At the end of a word, prefer the word over what follows it.
        let kind = match (kind_before, kind_after) {
            (Some(CharKind::Word), Some(CharKind::Space) | None) => CharKind::Word,
            (_, Some(kind)) => kind,
            (Some(kind), None) => kind,
            (None, None) => return offset..offset,
        };
        let matches = |c: char| c != '\n' && CharKind::of(c) == kind;
        let mut start = at;
        while start > 0 && matches(self.text.char(start - 1)) {
            start -= 1;
        }
        let mut end = at;
        while self.text.get_char(end).is_some_and(matches) {
            end += 1;
        }
        self.text.char_to_byte(start)..self.text.char_to_byte(end)
    }

    pub fn offset_to_utf16(&self, offset: usize) -> usize {
        self.text.char_to_utf16_cu(self.text.byte_to_char(offset))
    }

    pub fn offset_from_utf16(&self, offset: usize) -> usize {
        let offset = offset.min(self.text.len_utf16_cu());
        self.text.char_to_byte(self.text.utf16_cu_to_char(offset))
    }

    /// Case-insensitive unless the query has an uppercase letter.
    pub fn find(&self, query: &str) -> Vec<Range<usize>> {
        if query.is_empty() {
            return Vec::new();
        }
        let sensitive = query.chars().any(char::is_uppercase);
        // ASCII folding keeps byte offsets valid, which full lowercasing would not.
        let query = if sensitive {
            query.to_string()
        } else {
            query.to_ascii_lowercase()
        };
        let mut matches = Vec::new();
        for row in 0..self.row_count() {
            let start = self.row_start(row);
            let mut line = self.row_text(row);
            if !sensitive {
                line.make_ascii_lowercase();
            }
            matches.extend(
                line.match_indices(&query)
                    .map(|(index, found)| start + index..start + index + found.len()),
            );
        }
        matches
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharKind {
    Space,
    Word,
    Punctuation,
}

impl CharKind {
    fn of(character: char) -> Self {
        if character.is_whitespace() {
            Self::Space
        } else if character.is_alphanumeric() || character == '_' {
            Self::Word
        } else {
            Self::Punctuation
        }
    }
}

/// Ropey also treats lone carriage returns and a few exotic separators as line breaks, which
/// would put it out of step with the parser. Only `\n` ever enters the buffer.
fn normalize(text: &str) -> std::borrow::Cow<'_, str> {
    let is_break = |c: char| {
        matches!(
            c,
            '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    };
    if text.contains(is_break) {
        text.replace("\r\n", "\n").replace(is_break, "\n").into()
    } else {
        text.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    fn type_text(buffer: &mut Buffer, offset: usize, text: &str) {
        let before = Selection::caret(offset);
        let after = Selection::caret(offset + text.len());
        buffer.edit(offset..offset, text, before, after, true);
    }

    #[test]
    fn typing_undoes_as_one_step() {
        let mut buffer = Buffer::new("a\n");
        type_text(&mut buffer, 1, "b");
        type_text(&mut buffer, 2, "c");
        assert_eq!(buffer.text().to_string(), "abc\n");
        let (_, selection) = buffer.undo().unwrap();
        assert_eq!(buffer.text().to_string(), "a\n");
        assert_eq!(selection, Selection::caret(1));
        let (_, selection) = buffer.redo().unwrap();
        assert_eq!(buffer.text().to_string(), "abc\n");
        assert_eq!(selection, Selection::caret(3));
    }

    #[test]
    fn graphemes_and_words() {
        let buffer = Buffer::new("e\u{301}👨‍👩‍👧 app.kubernetes.io/name");
        assert_eq!(buffer.next_grapheme(0), 3);
        assert_eq!(buffer.previous_grapheme(3), 0);
        let family_end = buffer.next_grapheme(3);
        assert_eq!(buffer.slice(family_end..family_end + 1), " ");
        assert_eq!(buffer.previous_grapheme(family_end), 3);
        let app = family_end + 1;
        assert_eq!(buffer.word_range(app + 1), app..app + 3);
        assert_eq!(buffer.next_word(app), app + 3);
        assert_eq!(buffer.previous_word(app + 3), app);
    }

    #[test]
    fn only_newlines_break_lines() {
        let buffer = Buffer::new("a\r\nb\u{2028}c");
        assert_eq!(buffer.text().to_string(), "a\nb\nc");
        assert_eq!(buffer.row_count(), 3);
    }

    #[test]
    fn random_edits_match_a_string_and_undo_cleanly() {
        for seed in 0..60 {
            let mut rng = StdRng::seed_from_u64(seed);
            let original = "spec:\n  réplicas: 3\n  名前: x\n";
            let mut model = original.to_string();
            let mut buffer = Buffer::new(original);
            for _ in 0..40 {
                let boundaries: Vec<_> = model
                    .char_indices()
                    .map(|(i, _)| i)
                    .chain([model.len()])
                    .collect();
                let a = boundaries[rng.random_range(0..boundaries.len())];
                let b = boundaries[rng.random_range(0..boundaries.len())];
                let range = a.min(b)..a.max(b).min(a.min(b) + 12);
                let range = range.start..buffer.floor(range.end);
                let text = ["", "x", "\n", "  é\n", "- 名"][rng.random_range(0..5)];
                let edit = buffer.edit(
                    range.clone(),
                    text,
                    Selection::caret(range.start),
                    Selection::caret(range.start + text.len()),
                    rng.random(),
                );
                model.replace_range(range, text);
                assert_eq!(buffer.text().to_string(), model);
                assert_eq!(buffer.point(edit.new_end), edit.new_end_point);
                for row in 0..buffer.row_count() {
                    assert_eq!(buffer.row_text(row), model.split('\n').nth(row).unwrap());
                }
            }
            while buffer.undo().is_some() {}
            assert_eq!(buffer.text().to_string(), original);
            while buffer.redo().is_some() {}
            assert_eq!(buffer.text().to_string(), model);
        }
    }
}
