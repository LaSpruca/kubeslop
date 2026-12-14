//! Text from the platform: typing, input methods and dictation. The platform counts in UTF-16.

use std::ops::Range;

use gpui::{
    Bounds, ClipboardItem, Context, EntityInputHandler, Pixels, Point, UTF16Selection, Window,
};

use crate::{Editor, Mode, buffer::Selection};

impl Editor {
    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.buffer.offset_from_utf16(range.start)..self.buffer.offset_from_utf16(range.end)
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.buffer.offset_to_utf16(range.start)..self.buffer.offset_to_utf16(range.end)
    }

    fn type_text(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        if self.mode == Mode::Full && range.is_empty() {
            let next = self
                .buffer
                .text()
                .get_char(self.buffer.text().byte_to_char(range.end));
            // Typing over a closing character that is already there just moves past it.
            if matches!(text, "\"" | "'" | "]" | "}") && next == text.chars().next() {
                self.select(Selection::caret(range.end + text.len()), cx);
                return;
            }
            let at_end = next.is_none_or(|c| c.is_whitespace() || matches!(c, ']' | '}' | ','));
            let closing = match text {
                "[" => "]",
                "{" => "}",
                _ => "",
            };
            if at_end && !closing.is_empty() {
                let caret = range.start + text.len();
                self.edit(range, &format!("{text}{closing}"), false, cx);
                self.selection = Selection::caret(caret);
                return;
            }
        }
        self.edit(range, text, true, cx);
        let word = |c: char| c.is_alphanumeric() || matches!(c, '-' | '.' | '/' | '_' | ':' | ' ');
        if text.chars().count() == 1 && text.chars().all(word) {
            self.request_completions(false, cx);
        } else {
            self.completions = None;
        }
    }
}

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range);
        adjusted.replace(self.range_to_utf16(&range));
        Some(self.buffer.slice(range).to_string())
    }

    fn selected_text_range(
        &mut self,
        ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        if self.read_only && !ignore_disabled_input {
            return None;
        }
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selection.range()),
            reversed: self.selection.head < self.selection.tail,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.edit(self.selection.range(), &text, false, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = range
            .map(|range| self.range_from_utf16(&range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection.range());
        self.type_text(range, text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let composing = self.marked.is_some();
        let range = range
            .map(|range| self.range_from_utf16(&range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection.range());
        let start = range.start;
        self.edit(range, text, false, cx);
        if composing {
            // All the intermediate states of one composition undo together.
            self.buffer.merge_last_two();
        }
        self.marked = (!text.is_empty()).then(|| start..start + text.len());
        if let Some(selected) = selected {
            let base = self.buffer.offset_to_utf16(start);
            let length = text.encode_utf16().count();
            let range = base + selected.start.min(length)..base + selected.end.min(length);
            let range = self.range_from_utf16(&range);
            self.selection = Selection {
                tail: range.start,
                head: range.end,
            };
        }
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range);
        self.positions.as_ref()?.caret_bounds(self, range.start)
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let offset = self.positions.as_ref()?.offset_at(self, point);
        Some(self.buffer.offset_to_utf16(offset))
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.range_from_utf16(&range);
        self.select(
            Selection {
                tail: range.start,
                head: range.end,
            },
            cx,
        );
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.buffer.text().len_utf16_cu())
    }

    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool {
        !self.read_only
    }
}
