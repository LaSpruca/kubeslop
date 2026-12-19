use std::ops::Range;

use gpui::{ClipboardItem, Context, Div, InteractiveElement, Window, actions};

use crate::{
    Editor, Language, Mode,
    buffer::{Point, Selection},
    display_map::foldable_range,
};

actions!(
    editor,
    [
        Backspace,
        Delete,
        DeleteWordLeft,
        DeleteWordRight,
        DeleteToLineStart,
        DeleteToLineEnd,
        DeleteLine,
        Newline,
        Indent,
        Outdent,
        ToggleComment,
        MoveLeft,
        MoveRight,
        MoveUp,
        MoveDown,
        MoveWordLeft,
        MoveWordRight,
        MoveToLineStart,
        MoveToLineEnd,
        MoveToStart,
        MoveToEnd,
        PageUp,
        PageDown,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectWordLeft,
        SelectWordRight,
        SelectToLineStart,
        SelectToLineEnd,
        SelectToStart,
        SelectToEnd,
        SelectAll,
        SelectLine,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        MoveLineUp,
        MoveLineDown,
        Fold,
        Unfold,
        FoldAll,
        UnfoldAll,
        ToggleSoftWrap,
        ShowCompletions,
        Escape,
        Find,
        FindNext,
        FindPrevious,
    ]
);

impl Editor {
    pub(crate) fn register_actions(&self, element: Div, cx: &mut Context<Self>) -> Div {
        macro_rules! on {
            ($element:expr, $($action:ident => $handler:expr),* $(,)?) => {
                $element$(.on_action(cx.listener(
                    |this: &mut Self, _: &$action, window: &mut Window, cx: &mut Context<Self>| {
                        let handler: fn(&mut Self, &mut Window, &mut Context<Self>) = $handler;
                        handler(this, window, cx)
                    },
                )))*
            };
        }
        let element = on!(element,
            Backspace => |this, _, cx| this.delete_to(|this, head| this.backspace_target(head), cx),
            Delete => |this, _, cx| this.delete_to(|this, head| this.buffer.next_grapheme(head), cx),
            DeleteWordLeft => |this, _, cx| this.delete_to(|this, head| this.buffer.previous_word(head), cx),
            DeleteWordRight => |this, _, cx| this.delete_to(|this, head| this.buffer.next_word(head), cx),
            DeleteToLineStart => |this, _, cx| this.delete_to(|this, head| {
                let start = this.buffer.row_start(this.buffer.point(head).row);
                if start == head { this.buffer.previous_grapheme(head) } else { start }
            }, cx),
            DeleteToLineEnd => |this, _, cx| this.delete_to(|this, head| {
                let end = this.buffer.row_end(this.buffer.point(head).row);
                if end == head { this.buffer.next_grapheme(head) } else { end }
            }, cx),
            MoveLeft => |this, _, cx| {
                let range = this.selection.range();
                let target = if range.is_empty() { this.buffer.previous_grapheme(range.start) } else { range.start };
                this.move_head(target, false, cx);
            },
            MoveRight => |this, _, cx| {
                let range = this.selection.range();
                let target = if range.is_empty() { this.next_visible(range.end) } else { range.end };
                this.move_head(target, false, cx);
            },
            MoveWordLeft => |this, _, cx| this.move_head(this.buffer.previous_word(this.selection.head), false, cx),
            MoveWordRight => |this, _, cx| this.move_head(this.buffer.next_word(this.selection.head), false, cx),
            MoveToLineStart => |this, _, cx| this.move_head(this.line_start(), false, cx),
            MoveToLineEnd => |this, _, cx| this.move_head(this.line_end(), false, cx),
            MoveToStart => |this, _, cx| this.move_head(0, false, cx),
            MoveToEnd => |this, _, cx| this.move_head(this.buffer.len(), false, cx),
            SelectLeft => |this, _, cx| this.move_head(this.buffer.previous_grapheme(this.selection.head), true, cx),
            SelectRight => |this, _, cx| this.move_head(this.next_visible(this.selection.head), true, cx),
            SelectWordLeft => |this, _, cx| this.move_head(this.buffer.previous_word(this.selection.head), true, cx),
            SelectWordRight => |this, _, cx| this.move_head(this.buffer.next_word(this.selection.head), true, cx),
            SelectToLineStart => |this, _, cx| this.move_head(this.line_start(), true, cx),
            SelectToLineEnd => |this, _, cx| this.move_head(this.line_end(), true, cx),
            SelectToStart => |this, _, cx| this.move_head(0, true, cx),
            SelectToEnd => |this, _, cx| this.move_head(this.buffer.len(), true, cx),
        );
        on!(element,
            MoveUp => |this, _, cx| this.move_vertically(-1, false, cx),
            MoveDown => |this, _, cx| this.move_vertically(1, false, cx),
            SelectUp => |this, _, cx| this.move_vertically(-1, true, cx),
            SelectDown => |this, _, cx| this.move_vertically(1, true, cx),
            PageUp => |this, _, cx| this.move_vertically(-this.page_rows(), false, cx),
            PageDown => |this, _, cx| this.move_vertically(this.page_rows(), false, cx),
            SelectAll => |this, _, cx| {
                this.selection = Selection { tail: 0, head: this.buffer.len() };
                this.completions = None;
                cx.notify();
            },
            SelectLine => |this, _, cx| {
                let rows = this.selected_rows();
                let end = this.buffer.row_start(rows.end);
                let tail = this.buffer.row_start(rows.start);
                this.select(Selection { tail, head: end.max(this.buffer.row_end(rows.end - 1)) }, cx);
            },
            Newline => Self::newline,
            Indent => Self::indent,
            Outdent => Self::outdent,
            ToggleComment => |this, _, cx| this.toggle_comment(cx),
            DeleteLine => |this, _, cx| this.delete_line(cx),
            MoveLineUp => |this, _, cx| this.move_lines(false, cx),
            MoveLineDown => |this, _, cx| this.move_lines(true, cx),
            Copy => |this, _, cx| this.copy(false, cx),
            Cut => |this, _, cx| this.copy(true, cx),
            Paste => |this, _, cx| {
                let editor = cx.entity().downgrade();
                let later = move |text: String, cx: &mut gpui::App| {
                    editor.update(cx, |this, cx| this.edit(this.selection.range(), &text, false, cx)).ok();
                };
                if let Some(text) = crate::read_clipboard_text(cx, later) {
                    this.edit(this.selection.range(), &text, false, cx);
                }
            },
            Undo => |this, _, cx| this.travel(true, cx),
            Redo => |this, _, cx| this.travel(false, cx),
            Fold => |this, _, cx| this.fold_at_caret(cx),
            Unfold => |this, _, cx| {
                let row = this.buffer.point(this.selection.head).row;
                this.display_map.unfold(row);
                cx.notify();
            },
            FoldAll => |this, _, cx| this.fold_all(cx),
            UnfoldAll => |this, _, cx| { this.display_map.unfold_all(); cx.notify(); },
            ToggleSoftWrap => |this, _, cx| {
                this.soft_wrap = !this.soft_wrap;
                this.scroll.x = gpui::px(0.);
                this.reveal_caret = true;
                cx.notify();
            },
            ShowCompletions => |this, _, cx| this.request_completions(true, cx),
            Escape => Self::escape,
            Find => Self::open_find,
            FindNext => |this, _, cx| this.find_step(true, cx),
            FindPrevious => |this, _, cx| this.find_step(false, cx),
        )
    }

    fn delete_to(&mut self, target: impl Fn(&Self, usize) -> usize, cx: &mut Context<Self>) {
        let range = if self.selection.is_empty() {
            let head = self.selection.head;
            let target = target(self, head);
            head.min(target)..head.max(target)
        } else {
            self.selection.range()
        };
        if !range.is_empty() {
            self.edit(range, "", true, cx);
            if self.completions.is_some() {
                self.request_completions(false, cx);
            }
        }
    }

    /// Backspace in leading spaces removes a whole indentation step.
    fn backspace_target(&self, head: usize) -> usize {
        let point = self.buffer.point(head);
        let line = self.buffer.row_text(point.row);
        let before = &line[..point.column];
        if self.mode == Mode::Full && before.len() >= 2 && before.bytes().all(|b| b == b' ') {
            head - if before.len().is_multiple_of(2) { 2 } else { 1 }
        } else {
            self.buffer.previous_grapheme(head)
        }
    }

    /// Skips over folded text, which the caret can't be inside of.
    fn next_visible(&self, offset: usize) -> usize {
        let next = self.buffer.next_grapheme(offset);
        let mut row = self.buffer.point(next).row;
        if !self.display_map.is_hidden(row) {
            return next;
        }
        while row < self.buffer.row_count() && self.display_map.is_hidden(row) {
            row += 1;
        }
        if row < self.buffer.row_count() {
            self.buffer.row_start(row)
        } else {
            offset
        }
    }

    fn line_start(&self) -> usize {
        let point = self.buffer.point(self.selection.head);
        let index = self.display_map.row_for_point(point);
        let row = self.display_map.display_row(&self.buffer, index);
        let start = self.buffer.row_start(row.buffer_row);
        if !row.first {
            return start + row.columns.start;
        }
        let line = self.buffer.row_text(row.buffer_row);
        let indent = line.len() - line.trim_start().len();
        // First to the text, then to the margin.
        if point.column == indent {
            start
        } else {
            start + indent
        }
    }

    fn line_end(&self) -> usize {
        let point = self.buffer.point(self.selection.head);
        let index = self.display_map.row_for_point(point);
        let row = self.display_map.display_row(&self.buffer, index);
        let end = self.buffer.row_start(row.buffer_row) + row.columns.end;
        // The end of a wrapped row is the start of the next one, so stop just before it.
        if row.last {
            end
        } else {
            self.buffer.previous_grapheme(end)
        }
    }

    fn page_rows(&self) -> isize {
        self.positions
            .as_ref()
            .map_or(20, |positions| positions.visible_rows().max(2) as isize - 1)
    }

    fn move_vertically(&mut self, rows: isize, extend: bool, cx: &mut Context<Self>) {
        if self.completions.is_some() && !extend {
            self.move_completion(rows, cx);
            return;
        }
        if self.mode == Mode::SingleLine {
            // A field with suggestions shows them, as a drop-down would.
            if rows > 0 && !extend && self.assist.is_some() && !self.read_only {
                self.request_completions(true, cx);
            } else {
                cx.propagate();
            }
            return;
        }
        let point = self.buffer.point(self.selection.head);
        let index = self.display_map.row_for_point(point);
        let current = self.display_map.display_row(&self.buffer, index);
        let goal = self.goal_column.unwrap_or_else(|| {
            let line = self.buffer.row_text(current.buffer_row);
            let start = current.columns.start.min(point.column);
            line[start..point.column].chars().count()
        });
        let last = self.display_map.row_count() as isize - 1;
        let target = index as isize + rows;
        let head = if target < 0 {
            0
        } else if target > last {
            self.buffer.len()
        } else {
            let row = self.display_map.display_row(&self.buffer, target as usize);
            let line = self.buffer.row_text(row.buffer_row);
            let text = &line[row.columns.clone()];
            let column = text
                .char_indices()
                .nth(goal)
                .map_or(text.len(), |(index, _)| index);
            let offset = self.buffer.row_start(row.buffer_row) + row.columns.start + column;
            if column == text.len() && !row.last {
                self.buffer.previous_grapheme(offset)
            } else {
                offset
            }
        };
        self.move_head(head, extend, cx);
        self.goal_column = Some(goal);
    }

    fn newline(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.completions.is_some() {
            self.accept_completion(cx);
            return;
        }
        if self.mode == Mode::SingleLine {
            cx.propagate();
            return;
        }
        let range = self.selection.range();
        let point = self.buffer.point(range.start);
        let line = self.buffer.row_text(point.row);
        let before = &line[..point.column];
        let indent = next_indent(before, self.language, &self.indent_unit());
        self.edit(range, &format!("\n{indent}"), false, cx);
    }

    fn indent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.completions.is_some() {
            self.accept_completion(cx);
        } else if self.mode == Mode::SingleLine || self.read_only {
            window.focus_next(cx);
        } else if self.selection.is_empty() {
            let unit = self.indent_unit();
            let column = self.buffer.point(self.selection.head).column;
            // Spaces reach the next multiple of the unit, so a column of values lines up.
            let text = match unit.len() {
                _ if unit == "\t" => unit,
                width => " ".repeat(width - column % width),
            };
            self.edit(self.selection.range(), &text, true, cx);
        } else {
            let unit = self.indent_unit();
            self.edit_rows(cx, |line| {
                if line.is_empty() {
                    String::new()
                } else {
                    format!("{unit}{line}")
                }
            });
        }
    }

    fn outdent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Mode::SingleLine || self.read_only {
            window.focus_prev(cx);
            return;
        }
        let width = self.indent_unit().len();
        self.edit_rows(cx, |line| {
            if let Some(rest) = line.strip_prefix('\t') {
                return rest.to_string();
            }
            let spaces = line.bytes().take(width).take_while(|b| *b == b' ').count();
            line[spaces..].to_string()
        });
    }

    /// What one level of indentation is in this text: a tab where lines are indented with tabs,
    /// otherwise as many spaces as the shallowest indented line uses. YAML always uses two.
    pub(crate) fn indent_unit(&self) -> String {
        if self.language == Language::Yaml {
            return "  ".into();
        }
        let mut narrowest: Option<usize> = None;
        for row in 0..self.buffer.row_count().min(500) {
            let line = self.buffer.row_text(row);
            if line.starts_with('\t') {
                return "\t".into();
            }
            let spaces = line.len() - line.trim_start_matches(' ').len();
            if spaces > 0 && spaces < line.len() {
                narrowest = Some(narrowest.map_or(spaces, |narrowest| narrowest.min(spaces)));
            }
        }
        " ".repeat(narrowest.unwrap_or(2).clamp(2, 8))
    }

    fn toggle_comment(&mut self, cx: &mut Context<Self>) {
        let Some(prefix) = self.language.comment().filter(|_| self.mode == Mode::Full) else {
            return;
        };
        let lines: Vec<_> = self
            .selected_rows()
            .map(|row| self.buffer.row_text(row))
            .collect();
        let filled = || lines.iter().filter(|line| !line.trim().is_empty());
        let all_commented = filled().all(|line| line.trim_start().starts_with(prefix));
        // Comment at the shallowest indentation so the block keeps its shape.
        let indent = filled()
            .map(|line| line.len() - line.trim_start().len())
            .min()
            .unwrap_or(0);
        self.edit_rows(cx, |line| {
            if line.trim().is_empty() {
                line.to_string()
            } else if all_commented {
                let (space, rest) = line.split_at(line.len() - line.trim_start().len());
                let rest = rest.strip_prefix(prefix).unwrap_or(rest);
                let rest = rest.strip_prefix(' ').unwrap_or(rest);
                format!("{space}{rest}")
            } else {
                format!("{}{prefix} {}", &line[..indent], &line[indent..])
            }
        });
    }

    /// The lines the selection touches. A selection ending at the start of a line leaves it out.
    fn selected_rows(&self) -> Range<usize> {
        let range = self.selection.range();
        let start = self.buffer.point(range.start).row;
        let end = self.buffer.point(range.end);
        if end.column == 0 && end.row > start {
            start..end.row
        } else {
            start..end.row + 1
        }
    }

    /// Rewrites each selected line, keeping the selection on the same text.
    fn edit_rows(&mut self, cx: &mut Context<Self>, rewrite: impl Fn(&str) -> String) {
        if self.read_only {
            return;
        }
        let rows = self.selected_rows();
        let old: Vec<_> = rows.clone().map(|row| self.buffer.row_text(row)).collect();
        let new: Vec<_> = old.iter().map(|line| rewrite(line)).collect();
        if old == new {
            return;
        }
        let move_point = |offset: usize| {
            let point = self.buffer.point(offset);
            match point
                .row
                .checked_sub(rows.start)
                .filter(|index| *index < old.len())
            {
                Some(index) => {
                    let delta = new[index].len() as isize - old[index].len() as isize;
                    let column = (point.column as isize + delta).max(0) as usize;
                    Point::new(point.row, if point.column == 0 { 0 } else { column })
                }
                None => point,
            }
        };
        let (tail, head) = (
            move_point(self.selection.tail),
            move_point(self.selection.head),
        );
        let range = self.buffer.row_start(rows.start)..self.buffer.row_end(rows.end - 1);
        self.edit(range, &new.join("\n"), false, cx);
        self.selection = Selection {
            tail: self.buffer.offset(tail),
            head: self.buffer.offset(head),
        };
    }

    fn delete_line(&mut self, cx: &mut Context<Self>) {
        if self.mode == Mode::SingleLine {
            return;
        }
        let rows = self.selected_rows();
        let start = self.buffer.row_start(rows.start);
        if rows.end < self.buffer.row_count() {
            self.edit(start..self.buffer.row_start(rows.end), "", false, cx);
        } else {
            self.edit(start.saturating_sub(1)..self.buffer.len(), "", false, cx);
        }
    }

    fn move_lines(&mut self, down: bool, cx: &mut Context<Self>) {
        let rows = self.selected_rows();
        if self.mode == Mode::SingleLine
            || self.read_only
            || (down && rows.end >= self.buffer.row_count())
            || (!down && rows.start == 0)
        {
            return;
        }
        let (tail, head) = (
            self.buffer.point(self.selection.tail),
            self.buffer.point(self.selection.head),
        );
        let moved = rows
            .clone()
            .map(|row| self.buffer.row_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        let (first, last, text, shift) = if down {
            let other = self.buffer.row_text(rows.end);
            (rows.start, rows.end, format!("{other}\n{moved}"), 1)
        } else {
            let other = self.buffer.row_text(rows.start - 1);
            (
                rows.start - 1,
                rows.end - 1,
                format!("{moved}\n{other}"),
                -1,
            )
        };
        let range = self.buffer.row_start(first)..self.buffer.row_end(last);
        self.edit(range, &text, false, cx);
        let shifted =
            |point: Point| Point::new(point.row.saturating_add_signed(shift), point.column);
        self.selection = Selection {
            tail: self.buffer.offset(shifted(tail)),
            head: self.buffer.offset(shifted(head)),
        };
    }

    fn copy(&mut self, cut: bool, cx: &mut Context<Self>) {
        let range = if self.selection.is_empty() && self.mode == Mode::Full {
            // With nothing selected, copy the line.
            let row = self.buffer.point(self.selection.head).row;
            let end = if row + 1 < self.buffer.row_count() {
                self.buffer.row_start(row + 1)
            } else {
                self.buffer.len()
            };
            self.buffer.row_start(row)..end
        } else {
            self.selection.range()
        };
        if range.is_empty() {
            return;
        }
        let text = self.buffer.slice(range.clone()).to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        if cut {
            self.edit(range, "", false, cx);
        }
    }

    fn travel(&mut self, back: bool, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let step = if back {
            self.buffer.undo()
        } else {
            self.buffer.redo()
        };
        if let Some((edits, selection)) = step {
            for edit in &edits {
                self.syntax.interpolate(edit);
            }
            self.display_map.edit_all(&self.buffer, &edits);
            self.selection = selection;
            self.marked = None;
            self.completions = None;
            self.did_edit(cx);
        }
    }

    pub(crate) fn toggle_fold(&mut self, row: usize, cx: &mut Context<Self>) {
        if self.display_map.is_folded(row) {
            self.display_map.unfold(row);
        } else if let Some(rows) = foldable_range(&self.buffer, row, self.language) {
            self.fold_rows(rows);
        }
        cx.notify();
    }

    fn fold_rows(&mut self, rows: Range<usize>) {
        // Text can't stay selected where it can't be seen.
        for end in [&mut self.selection.tail, &mut self.selection.head] {
            let row = self.buffer.point(*end).row;
            if row > rows.start && row <= rows.end {
                *end = self.buffer.row_end(rows.start);
            }
        }
        self.display_map.fold(rows);
    }

    fn fold_at_caret(&mut self, cx: &mut Context<Self>) {
        let caret = self.buffer.point(self.selection.head).row;
        // The nearest block around the caret that isn't folded yet.
        let rows = (0..=caret)
            .rev()
            .filter(|row| !self.display_map.is_folded(*row))
            .filter_map(|row| foldable_range(&self.buffer, row, self.language))
            .find(|rows| rows.end >= caret);
        if let Some(rows) = rows {
            self.fold_rows(rows);
            cx.notify();
        }
    }

    fn fold_all(&mut self, cx: &mut Context<Self>) {
        let mut row = 0;
        while row < self.buffer.row_count() {
            row = match foldable_range(&self.buffer, row, self.language) {
                Some(rows) => {
                    let next = rows.end + 1;
                    self.fold_rows(rows);
                    next
                }
                None => row + 1,
            };
        }
        cx.notify();
    }

    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.completions.take().is_some() || self.hover.take().is_some() {
            self.completion_task = None;
            cx.notify();
        } else if self.find.is_some() {
            self.close_find(window, cx);
        } else if self.mode == Mode::Full && !self.selection.is_empty() {
            self.select(Selection::caret(self.selection.head), cx);
        } else {
            cx.propagate();
        }
    }
}

/// The indentation for a line that follows `before`: the same as that line's, and one level more
/// after whatever opens a block in the language.
fn next_indent(before: &str, language: Language, unit: &str) -> String {
    let trimmed = before.trim_start_matches([' ', '\t']);
    let mut indent = before[..before.len() - trimmed.len()].to_string();
    let content = trimmed.trim_end();
    if language
        .comment()
        .is_some_and(|prefix| content.starts_with(prefix))
    {
        return indent;
    }
    let opens_block = match language {
        Language::Yaml => {
            let mut rest = trimmed;
            // Keys after a dash line up with the first key.
            while let Some(item) = rest.strip_prefix("- ") {
                indent.push_str("  ");
                rest = item;
            }
            content.ends_with(':')
                || content.ends_with(": |")
                || content.ends_with(": >")
                || content.ends_with(": |-")
                || content.ends_with(": >-")
        }
        Language::Shell => {
            content.ends_with(['{', '(', '['])
                || [" then", " do", "else", " in"]
                    .iter()
                    .any(|word| content.ends_with(word))
                || matches!(content, "then" | "do")
        }
        Language::Apache => {
            content.starts_with('<') && !content.starts_with("</") && content.ends_with('>')
        }
        _ if language.has_braces() => content.ends_with(['{', '[', '(']),
        _ => content.ends_with(['{', '[']) && !content.starts_with('['),
    };
    if opens_block && language != Language::Yaml {
        indent.push_str(unit);
    } else if opens_block {
        indent.push_str("  ");
    }
    indent
}

#[cfg(test)]
mod tests {
    use super::next_indent;
    use crate::Language;

    #[test]
    fn indents_after_yaml_structure() {
        let yaml = |before| next_indent(before, Language::Yaml, "  ");
        assert_eq!(yaml("spec:"), "  ");
        assert_eq!(yaml("  - name: web"), "    ");
        assert_eq!(yaml("  - env:"), "      ");
        assert_eq!(yaml("  image: nginx"), "  ");
        assert_eq!(yaml("  run: |"), "    ");
        assert_eq!(yaml("  # note:"), "  ");
    }

    #[test]
    fn indents_after_brackets_and_blocks() {
        assert_eq!(next_indent("\tserver {", Language::Nginx, "\t"), "\t\t");
        assert_eq!(
            next_indent("    listen 80;", Language::Nginx, "    "),
            "    "
        );
        assert_eq!(next_indent("{", Language::Json, "  "), "  ");
        assert_eq!(
            next_indent("if [ -n \"$A\" ]; then", Language::Shell, "  "),
            "  "
        );
        assert_eq!(
            next_indent("  for a in b; do", Language::Shell, "  "),
            "    "
        );
        assert_eq!(next_indent("[server]", Language::Toml, "  "), "");
        assert_eq!(next_indent("ports = [", Language::Toml, "  "), "  ");
        assert_eq!(next_indent("key:", Language::Ini, "  "), "");
        assert_eq!(next_indent("<IfModule a>", Language::Apache, "  "), "  ");
        assert_eq!(
            next_indent("  RewriteEngine On", Language::Apache, "  "),
            "  "
        );
        assert_eq!(next_indent("function a() {", Language::Php, "    "), "    ");
    }
}
