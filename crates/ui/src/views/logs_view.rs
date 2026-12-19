use std::{cell::RefCell, collections::VecDeque, ops::Range, rc::Rc};

use editor::{Editor, EditorEvent};
use futures::StreamExt as _;
use gpui::{
    App, Bounds, ClipboardItem, Context, Entity, FocusHandle, Focusable, FontStyle, FontWeight,
    Hsla, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Point,
    Render, ScrollEvent, ScrollStrategy, SharedString, Styled, StyledText, Task, TextRun,
    UnderlineStyle, UniformListScrollHandle, Window, actions, canvas, div, prelude::*, px,
    uniform_list,
};
use services_api::{Event, LogLine, LogQuery, ObjectRef, ServiceError, Tone, Topic};
use unicode_width::UnicodeWidthChar as _;

use crate::{
    ansi::{self, Emphasis, Span},
    assets::IconName,
    components::{
        Button, Icon, IconButton, MenuItem, OneWayScroll as _, ScrollbarState, banner, checkbox,
        empty, scrollbar,
    },
    overlays,
    stores::{AppState, contexts::Selected},
    theme,
    time::format,
};

const LIMIT: usize = 20_000;
/// Lines can be long, such as JSON logs, so the count alone doesn't bound the memory.
const LIMIT_BYTES: usize = 16 << 20;
const TAIL: u32 = 1000;
const LINE_HEIGHT: f32 = 18.;
const FONT_SIZE: f32 = 12.;
const PADDING: f32 = 16.;
const GAP: f32 = 12.;
/// Lines are not wrapped narrower than this: a view with less room scrolls sideways.
const LEAST_COLUMNS: usize = 20;
/// The length of a timestamp, such as 12:04:31.250.
const TIME_COLUMNS: usize = 12;

actions!(logs, [Copy, SelectAll]);

pub fn bind_keys(cx: &mut App) {
    let bindings: Vec<(&str, Box<dyn gpui::Action>)> = vec![
        ("secondary-c", Box::new(Copy)),
        ("secondary-a", Box::new(SelectAll)),
    ];
    editor::bind(cx, Some("Logs"), bindings);
}

/// A line as shown: its text without escape codes, and how its parts are drawn.
struct Line {
    log: LogLine,
    spans: Vec<Span>,
    /// How many characters wide the text is. Some, such as emoji, count for two.
    columns: usize,
    has_wide: bool,
}

impl Line {
    fn new(mut log: LogLine) -> Self {
        let spans = ansi::strip(&mut log.text);
        let (mut columns, mut has_wide) = (0, false);
        for character in log.text.chars() {
            let width = character.width().unwrap_or(0);
            columns += width;
            has_wide |= width > 1;
        }
        Self {
            log,
            spans,
            columns,
            has_wide,
        }
    }

    fn row_count(&self, wrap: Option<usize>) -> usize {
        match wrap {
            Some(columns) if self.columns > columns => {
                if self.has_wide {
                    rows(&self.log.text, columns).count()
                } else {
                    self.columns.div_ceil(columns)
                }
            }
            _ => 1,
        }
    }
}

/// A line the filter lets through. Both are counted from the first ever received.
struct Match {
    line: usize,
    first_row: usize,
}

/// A row as drawn last: its part of the line's text, and where that is.
struct DrawnRow {
    line: usize,
    text: Range<usize>,
    bounds: Bounds<Pixels>,
}

/// A place in the text: the line, counted from the first line ever received, and a byte in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    line: usize,
    offset: usize,
}

pub struct LogsView {
    query: LogQuery,
    containers: Vec<String>,
    lines: VecDeque<Line>,
    matching: VecDeque<Match>,
    /// The row after those of the last matching line.
    end_row: usize,
    /// The longest matching line and pod name, to know how far there is to scroll.
    longest: usize,
    longest_pod: usize,
    dropped: usize,
    /// The length of the text of every line kept.
    bytes: usize,
    filter: Entity<Editor>,
    needle: String,
    timestamps: bool,
    wrap: bool,
    /// The width there is for the lines, once they have been drawn.
    width: Option<Pixels>,
    follow: bool,
    error: Option<ServiceError>,
    scroll: UniformListScrollHandle,
    scrollbars: [ScrollbarState; 2],
    stream: Task<()>,
    /// Where the selection started, and where it has got to.
    selection: Option<(Position, Position)>,
    selecting: bool,
    /// To find what the mouse is over.
    drawn: Rc<RefCell<Vec<DrawnRow>>>,
    /// The width of a character: logs are in a monospaced font.
    advance: Pixels,
    lines_focus: FocusHandle,
}

impl LogsView {
    pub fn new(
        object: ObjectRef,
        containers: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = editor::text_field("Filter lines…", window, cx);
        cx.subscribe(&filter, |this, filter, event, cx| {
            if *event == EditorEvent::Edited {
                let needle = filter.read(cx).text().to_lowercase();
                this.set_needle(needle);
                cx.notify();
            }
        })
        .detach();
        let text_system = window.text_system();
        let font_id = text_system.resolve_font(&gpui::font(theme::MONO));
        let advance = text_system
            .advance(font_id, px(FONT_SIZE), 'm')
            .map_or(px(FONT_SIZE * 0.6), |advance| advance.width);
        let mut view = Self {
            query: LogQuery {
                object,
                container: containers.first().cloned().filter(|_| containers.len() > 1),
                tail: TAIL,
                previous: false,
            },
            containers,
            lines: VecDeque::new(),
            matching: VecDeque::new(),
            end_row: 0,
            longest: 0,
            longest_pod: 0,
            dropped: 0,
            bytes: 0,
            filter,
            needle: String::new(),
            timestamps: false,
            wrap: true,
            width: None,
            follow: true,
            error: None,
            scroll: UniformListScrollHandle::new(),
            scrollbars: Default::default(),
            stream: Task::ready(()),
            selection: None,
            selecting: false,
            drawn: Rc::default(),
            advance,
            lines_focus: cx.focus_handle(),
        };
        view.restart(cx);
        view
    }

    fn restart(&mut self, cx: &mut Context<Self>) {
        self.lines.clear();
        self.matching.clear();
        self.end_row = 0;
        self.longest = 0;
        self.longest_pod = 0;
        self.dropped = 0;
        self.bytes = 0;
        self.error = None;
        self.selection = None;
        let mut events = AppState::get(cx)
            .services
            .subscribe(Topic::Logs(self.query.clone()));
        self.stream = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update(cx, |this, cx| this.receive(event, cx)).is_err() {
                    break;
                }
            }
        });
        cx.notify();
    }

    fn receive(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Logs(lines) => {
                self.error = None;
                let wrap = self.wrap_columns();
                for log in lines {
                    let line = Line::new(log);
                    self.bytes += line.log.text.len();
                    self.longest_pod = self.longest_pod.max(line.log.pod.len());
                    self.lines.push_back(line);
                    self.match_line(self.lines.len() - 1, wrap);
                }
                if self.wrap_columns() != wrap {
                    self.lay_out();
                }
                while self.lines.len() > LIMIT || self.bytes > LIMIT_BYTES {
                    let Some(line) = self.lines.pop_front() else {
                        break;
                    };
                    self.bytes -= line.log.text.len();
                    self.dropped += 1;
                }
                while self
                    .matching
                    .front()
                    .is_some_and(|matched| matched.line < self.dropped)
                {
                    self.matching.pop_front();
                }
                if self.follow {
                    self.scroll_to_end();
                }
            }
            Event::Failed(error) => self.error = Some(error),
            _ => return,
        }
        cx.notify();
    }

    fn scroll_to_end(&self) {
        if let Some(last) = self.visible_rows().checked_sub(1) {
            self.scroll.scroll_to_item(last, ScrollStrategy::Bottom);
        }
    }

    fn shows_pods(&self) -> bool {
        !self.query.object.kind.is("", "pods")
    }

    /// The width of what comes before the text.
    fn prefix_width(&self) -> Pixels {
        let mut width = px(0.);
        if self.timestamps {
            width += self.advance * TIME_COLUMNS as f32 + px(GAP);
        }
        if self.shows_pods() {
            width += self.advance * self.longest_pod as f32 + px(GAP);
        }
        width
    }

    /// How long a row may be, when lines are wrapped.
    fn wrap_columns(&self) -> Option<usize> {
        let room = self.width.filter(|_| self.wrap)? - self.prefix_width() - px(2. * PADDING);
        Some(((room / self.advance).max(0.) as usize).max(LEAST_COLUMNS))
    }

    /// How many rows the matching lines take.
    fn visible_rows(&self) -> usize {
        self.end_row - self.first_row()
    }

    /// The lines before it have been dropped.
    fn first_row(&self) -> usize {
        self.matching
            .front()
            .map_or(self.end_row, |matched| matched.first_row)
    }

    fn match_line(&mut self, index: usize, wrap: Option<usize>) {
        let Some(line) = self.lines.get(index).filter(|line| self.matches(line)) else {
            return;
        };
        let (columns, row_count) = (line.columns, line.row_count(wrap));
        self.longest = self.longest.max(columns);
        self.matching.push_back(Match {
            line: self.dropped + index,
            first_row: self.end_row,
        });
        self.end_row += row_count;
    }

    /// Works out which lines to show, and which rows each takes. The line at the top stays there.
    fn lay_out(&mut self) {
        self.lay_out_lines(0..self.lines.len());
    }

    /// As [`Self::lay_out`], checking only `candidates`, indexes of lines kept.
    fn lay_out_lines(&mut self, candidates: impl Iterator<Item = usize>) {
        let scrolled = -self.scroll.0.borrow().base_handle.offset().y / px(LINE_HEIGHT);
        let top = scrolled.max(0.) as usize + self.first_row();
        let top = self
            .matching
            .partition_point(|matched| matched.first_row <= top)
            .checked_sub(1)
            .and_then(|at| self.matching.get(at))
            .map(|matched| matched.line);
        self.matching.clear();
        self.end_row = 0;
        self.longest = 0;
        let wrap = self.wrap_columns();
        for index in candidates {
            self.match_line(index, wrap);
        }
        if self.follow {
            self.scroll_to_end();
        } else if let Some(top) = top {
            let at = self.matching.partition_point(|matched| matched.line < top);
            if let Some(matched) = self.matching.get(at) {
                self.scroll
                    .scroll_to_item_strict(matched.first_row, ScrollStrategy::Top);
            }
        }
    }

    fn set_width(&mut self, width: Pixels, cx: &mut Context<Self>) {
        if self.width == Some(width) {
            return;
        }
        let before = self.wrap_columns();
        self.width = Some(width);
        if self.wrap_columns() != before {
            self.lay_out();
            cx.notify();
        }
    }

    fn matches(&self, line: &Line) -> bool {
        self.needle.is_empty()
            || contains_ignoring_case(&line.log.text, &self.needle)
            || line.log.pod.contains(&self.needle)
    }

    /// Filters by `needle`, which is lowercase. Typing more only ever hides lines, so then only
    /// the lines shown are checked again.
    fn set_needle(&mut self, needle: String) {
        let narrower = needle.contains(&self.needle);
        self.needle = needle;
        if narrower {
            let shown: Vec<_> = self
                .matching
                .iter()
                .map(|matched| matched.line - self.dropped)
                .collect();
            self.lay_out_lines(shown.into_iter());
        } else {
            self.lay_out();
        }
    }

    /// Filters as typing `text` into the filter field does.
    #[cfg(test)]
    pub fn filter_lines(&mut self, text: &str) {
        self.set_needle(text.to_lowercase());
    }

    /// The text of a line as shown, counting the lines the filter lets through.
    #[cfg(test)]
    pub fn shown(&self, index: usize) -> Option<&str> {
        let line = self.line(self.matching.get(index)?.line)?;
        Some(&line.log.text)
    }

    fn line(&self, absolute: usize) -> Option<&Line> {
        self.lines.get(absolute.checked_sub(self.dropped)?)
    }

    /// The place under the mouse, going by the rows drawn last. Above or below them, the
    /// nearest row drawn.
    fn position_at(&self, point: Point<Pixels>) -> Option<Position> {
        let drawn = self.drawn.borrow();
        let distance = |bounds: &Bounds<Pixels>| {
            if point.y < bounds.top() {
                bounds.top() - point.y
            } else if point.y > bounds.bottom() {
                point.y - bounds.bottom()
            } else {
                px(0.)
            }
        };
        let row = drawn.iter().min_by_key(|row| distance(&row.bounds))?;
        let text = self.line(row.line)?.log.text.get(row.text.clone())?;
        let column = ((point.x - row.bounds.left()) / self.advance).max(0.);
        Some(Position {
            line: row.line,
            offset: row.text.start + offset_at(text, column),
        })
    }

    fn ordered_selection(&self) -> Option<(Position, Position)> {
        let (anchor, head) = self.selection?;
        Some((anchor.min(head), anchor.max(head)))
    }

    /// The part of a line that is selected, if any.
    fn selected_in(&self, absolute: usize, length: usize) -> Option<Range<usize>> {
        let (start, end) = self.ordered_selection()?;
        if absolute < start.line || absolute > end.line {
            return None;
        }
        let from = if absolute == start.line {
            start.offset
        } else {
            0
        };
        let to = if absolute == end.line {
            end.offset
        } else {
            length
        };
        (from < to).then(|| from.min(length)..to.min(length))
    }

    /// The selected text, from the lines the filter lets through.
    fn selected_text(&self) -> Option<String> {
        let (start, end) = self.ordered_selection()?;
        let lines: Vec<_> = self
            .matching
            .iter()
            .map(|matched| matched.line)
            .filter(|absolute| (start.line..=end.line).contains(absolute))
            .filter_map(|absolute| {
                let text = &self.line(absolute)?.log.text;
                let from = if absolute == start.line {
                    start.offset
                } else {
                    0
                };
                let to = if absolute == end.line {
                    end.offset
                } else {
                    text.len()
                };
                text.get(from.min(text.len())..to.min(text.len()))
            })
            .collect();
        Some(lines.join("\n")).filter(|text| !text.is_empty())
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// Copy and Select all, which the keys also do.
    fn context_menu(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        window.focus(&self.lines_focus, cx);
        let focus = &self.lines_focus;
        let items = vec![
            overlays::command(
                "Copy",
                Box::new(Copy),
                self.selected_text().is_some(),
                focus,
                window,
                cx,
            ),
            overlays::command(
                "Select all",
                Box::new(SelectAll),
                !self.matching.is_empty(),
                focus,
                window,
                cx,
            ),
        ];
        overlays::show_menu(items, event.position, window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let (Some(first), Some(last)) = (self.matching.front(), self.matching.back()) else {
            return;
        };
        let (first, last) = (first.line, last.line);
        let length = self.line(last).map_or(0, |line| line.log.text.len());
        self.selection = Some((
            Position {
                line: first,
                offset: 0,
            },
            Position {
                line: last,
                offset: length,
            },
        ));
        self.follow = false;
        cx.notify();
    }

    /// The lines the filter lets through, as they are shown: with their time when times are
    /// shown, and with their pod when there are several.
    pub fn text_to_save(&self) -> String {
        let many_pods = !self.query.object.kind.is("", "pods");
        let lines = self
            .matching
            .iter()
            .filter_map(|matched| self.line(matched.line));
        lines
            .map(|line| saved_line(&line.log, self.timestamps, many_pods) + "\n")
            .collect()
    }

    /// Named after what the logs are of, so that several saved files can be told apart.
    fn file_name(&self) -> String {
        let mut name = self.query.object.name.to_string();
        if let Some(container) = &self.query.container {
            name += &format!("-{container}");
        }
        if self.query.previous {
            name += "-previous";
        }
        name + ".log"
    }

    pub fn save(&mut self, cx: &mut Context<Self>) {
        let state = AppState::get(cx).clone();
        let count = self.matching.len();
        let saved = state
            .host
            .save_file(&self.file_name(), self.text_to_save(), cx);
        cx.spawn(async move |_, cx| {
            let (tone, title, body) = match saved.await {
                Ok(None) => return,
                Ok(Some(place)) => (Tone::Good, format!("Saved {count} lines"), place),
                Err(error) => (
                    Tone::Error,
                    "The logs weren't saved".into(),
                    format!("{error:#}"),
                ),
            };
            state.notifications.update(cx, |notifications, cx| {
                notifications.push(tone, title, body, cx)
            });
        })
        .detach();
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.lines_focus, cx);
        let Some(at) = self.position_at(event.position) else {
            return;
        };
        let text = self.line(at.line).map_or("", |line| line.log.text.as_str());
        self.selection = Some(match event.click_count {
            1 if event.modifiers.shift => match self.selection {
                Some((anchor, _)) => (anchor, at),
                None => (at, at),
            },
            1 => (at, at),
            2 => {
                let words = word_around(text, at.offset);
                let place = |offset| Position {
                    line: at.line,
                    offset,
                };
                (place(words.start), place(words.end))
            }
            _ => (
                Position {
                    line: at.line,
                    offset: 0,
                },
                Position {
                    line: at.line,
                    offset: text.len(),
                },
            ),
        });
        self.selecting = true;
        if event.click_count > 1 {
            // A selection is something to read: the text holds still for it.
            self.follow = false;
        }
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting || event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let Some(at) = self.position_at(event.position) else {
            return;
        };
        if let Some((anchor, head)) = &mut self.selection
            && *head != at
        {
            *head = at;
            if *anchor != at {
                self.follow = false;
            }
            cx.notify();
        }
    }

    fn mouse_up(&mut self, _: &gpui::MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.selecting = false;
        if self.selection.is_some_and(|(anchor, head)| anchor == head) {
            self.selection = None;
            cx.notify();
        }
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<gpui::Div> {
        let wrap = self.wrap_columns();
        let (first, end) = (range.start + self.first_row(), range.end + self.first_row());
        let from = self
            .matching
            .partition_point(|matched| matched.first_row <= first)
            .saturating_sub(1);
        let longest = wrap.unwrap_or(self.longest) as f32;
        let width = self.prefix_width() + self.advance * longest + px(2. * PADDING);
        let mut drawn = Vec::with_capacity(range.len());
        for (index, matched) in self.matching.iter().enumerate().skip(from) {
            if matched.first_row >= end {
                break;
            }
            let Some(line) = self.line(matched.line) else {
                continue;
            };
            let color = level_color(&line.log.text);
            let selected = self.selected_in(matched.line, line.log.text.len());
            drawn.extend(
                rows(&line.log.text, wrap.unwrap_or(usize::MAX))
                    .enumerate()
                    .skip(first.saturating_sub(matched.first_row))
                    .take(end - matched.first_row.max(first))
                    .map(|(row, text)| {
                        self.render_row(index, matched.line, row, text, selected.clone(), color)
                            .min_w(width)
                    }),
            );
        }
        drawn
    }

    fn render_row(
        &self,
        index: usize,
        absolute: usize,
        row: usize,
        range: Range<usize>,
        selected: Option<Range<usize>>,
        color: Hsla,
    ) -> gpui::Div {
        let line = self.line(absolute);
        // The rows after a line's first leave the room empty, so that the text lines up.
        let log = line.map(|line| &line.log).filter(|_| row == 0);
        let time = self.timestamps.then(|| {
            let time = log.and_then(|log| log.time).map(|time| {
                format!(
                    "{}.{:03}",
                    format(time.div_euclid(1000), "%H:%M:%S"),
                    time.rem_euclid(1000)
                )
            });
            div()
                .flex_none()
                .w(self.advance * TIME_COLUMNS as f32)
                .text_color(theme::faint())
                .children(time)
        });
        let pod = self.shows_pods().then(|| {
            div()
                .flex_none()
                .w(self.advance * self.longest_pod as f32)
                .text_color(theme::folder())
                .children(log.map(|log| log.pod.to_string()))
        });
        let (text, spans) = line.map_or(("", [].as_slice()), |line| {
            (line.log.text.as_str(), line.spans.as_slice())
        });
        let runs = runs(range.clone(), spans, selected, color);
        let text = SharedString::from(text.get(range.clone()).unwrap_or_default().to_string());
        let drawn = self.drawn.clone();
        div()
            .h(px(LINE_HEIGHT))
            .px(px(PADDING))
            .flex()
            .items_center()
            .gap(px(GAP))
            .whitespace_nowrap()
            .children(time)
            .children(pod)
            .child(
                div()
                    .debug_selector(move || match row {
                        0 => format!("log text {index}"),
                        _ => format!("log text {index} row {row}"),
                    })
                    .relative()
                    .flex_none()
                    .h_full()
                    .flex()
                    .items_center()
                    .child(StyledText::new(text).with_runs(runs))
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                drawn.borrow_mut().push(DrawnRow {
                                    line: absolute,
                                    text: range,
                                    bounds,
                                });
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    ),
            )
    }
}

/// Splits a line into rows of at most `columns` characters, as terminals do. There is always one.
fn rows(text: &str, columns: usize) -> impl Iterator<Item = Range<usize>> {
    let mut next = Some(0);
    std::iter::from_fn(move || {
        let start = next?;
        let mut used = 0;
        let end = text[start..].char_indices().find_map(|(at, character)| {
            used += character.width().unwrap_or(0);
            // However narrow the row, it takes one character, or there would be no end to them.
            (used > columns && at > 0).then_some(start + at)
        });
        next = end;
        Some(start..end.unwrap_or(text.len()))
    })
}

/// The byte of `text` nearest to a place given in columns.
fn offset_at(text: &str, column: f32) -> usize {
    let mut passed = 0.;
    for (at, character) in text.char_indices() {
        let width = character.width().unwrap_or(0) as f32;
        if column < passed + width / 2. {
            return at;
        }
        passed += width;
    }
    text.len()
}

/// The runs to draw part of a line with: its own colours where it has them, the colour for its level
/// elsewhere, and the selection behind.
fn runs(
    part: Range<usize>,
    spans: &[Span],
    selected: Option<Range<usize>>,
    color: Hsla,
) -> Vec<TextRun> {
    let mut cuts = vec![part.start, part.end];
    for span in spans {
        cuts.extend([span.range.start, span.range.end]);
    }
    if let Some(selected) = &selected {
        cuts.extend([selected.start, selected.end]);
    }
    cuts.retain(|cut| (part.start..=part.end).contains(cut));
    cuts.sort_unstable();
    cuts.dedup();
    cuts.windows(2)
        .map(|pair| {
            let (start, end) = (pair[0], pair[1]);
            let emphasis = spans
                .iter()
                .find(|span| span.range.contains(&start))
                .map_or_else(Emphasis::default, |span| span.emphasis);
            let mut font = gpui::font(theme::MONO);
            if emphasis.bold {
                font.weight = FontWeight::BOLD;
            }
            if emphasis.italic {
                font.style = FontStyle::Italic;
            }
            let mut color = emphasis.color.and_then(ansi::resolve).unwrap_or(color);
            if emphasis.faint {
                color = color.opacity(0.6);
            }
            let selected = selected
                .as_ref()
                .is_some_and(|range| range.contains(&start));
            TextRun {
                len: end - start,
                font,
                color,
                background_color: if selected {
                    Some(theme::accent().opacity(0.35))
                } else {
                    emphasis.background.and_then(ansi::resolve)
                },
                underline: emphasis.underline.then(|| UnderlineStyle {
                    thickness: px(1.),
                    color: Some(color),
                    wavy: false,
                }),
                strikethrough: None,
            }
        })
        .collect()
}

/// The word around a byte of `text`, for a double click.
fn word_around(text: &str, offset: usize) -> Range<usize> {
    let is_word = |character: char| character.is_alphanumeric() || "_-./:@".contains(character);
    let offset = offset.min(text.len());
    let start = text[..offset]
        .char_indices()
        .rev()
        .take_while(|(_, character)| is_word(*character))
        .last()
        .map_or(offset, |(at, _)| at);
    let end = text[offset..]
        .char_indices()
        .find(|(_, character)| !is_word(*character))
        .map_or(text.len(), |(at, _)| offset + at);
    start..end
}

/// Colours lines that announce themselves as a warning or an error, in the common formats:
/// a level field, an upper-case or bracketed word near the start, or klog's leading letter.
fn level_color(text: &str) -> Hsla {
    let classify = |word: &str| match word.to_lowercase().as_str() {
        "error" | "err" | "fatal" | "panic" | "critical" | "crit" => Some(theme::error()),
        "warn" | "warning" => Some(theme::warning()),
        _ => None,
    };
    let start: String = text.chars().take(200).collect();
    for field in ["level", "severity", "lvl"] {
        if let Some((_, rest)) = start.split_once(field) {
            let rest = rest.trim_start_matches(['"', '=', ':', ' ']);
            let word = rest
                .split(|character: char| !character.is_alphanumeric())
                .next();
            return word.and_then(classify).unwrap_or_else(theme::text);
        }
    }
    let klog = start
        .get(1..5)
        .is_some_and(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()));
    match start.chars().next() {
        Some('E' | 'F') if klog => return theme::error(),
        Some('W') if klog => return theme::warning(),
        _ => {}
    }
    start
        .split(|character: char| character.is_whitespace() || character == ':')
        .take(6)
        .filter(|word| {
            word.starts_with('[') || word.chars().all(|character| character.is_ascii_uppercase())
        })
        .find_map(|word| classify(word.trim_matches(['[', ']'])))
        .unwrap_or_else(theme::text)
}

impl Focusable for LogsView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.filter.focus_handle(cx)
    }
}

impl Render for LogsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn.borrow_mut().clear();
        let toggle = |id: &'static str, label: &'static str, on: bool| {
            let state = if on { Selected::All } else { Selected::None };
            div()
                .id(id)
                .debug_selector(move || format!("toggle {id}"))
                .flex_none()
                .flex()
                .items_center()
                .gap_1p5()
                .cursor_pointer()
                .child(checkbox("box", state))
                .child(label)
        };
        let container = (self.containers.len() > 1).then(|| {
            let this = cx.entity();
            let names = self.containers.clone();
            let current = self.query.container.clone();
            Button::new(
                "container",
                current.clone().unwrap_or_else(|| "All containers".into()),
            )
            .icon(IconName::ChevronDown)
            .on_click(move |event, window, cx| {
                let items = std::iter::once(None)
                    .chain(names.iter().cloned().map(Some))
                    .map(|name| {
                        let this = this.clone();
                        let label = name.clone().unwrap_or_else(|| "All containers".into());
                        let on = name == current;
                        MenuItem::new(label, IconName::Workloads, move |_, cx| {
                            this.update(cx, |this, cx| {
                                this.query.container = name.clone();
                                this.restart(cx);
                            })
                        })
                        .checked(on)
                    })
                    .collect();
                overlays::show_menu(items, event.position(), window, cx);
            })
        });
        let count = self.matching.len();
        let this = cx.entity();
        let measure = canvas(
            move |bounds, window, cx| {
                // This changes what is being drawn, so it waits for the next frame.
                window.defer(cx, move |_, cx| {
                    this.update(cx, |this, cx| this.set_width(bounds.size.width, cx))
                });
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let bar = div()
            .flex_none()
            .min_h(px(40.))
            .py(px(6.))
            .px_4()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_4()
            .gap_y_1()
            .border_b_1()
            .border_color(theme::border())
            .text_size(px(12.))
            .text_color(theme::muted())
            .child(
                div()
                    .flex_1()
                    .max_w(px(360.))
                    .min_w(px(160.))
                    .h(px(26.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::panel())
                    .text_color(theme::text())
                    .child(Icon::new(IconName::Search).size(12.).color(theme::faint()))
                    .child(div().flex_1().min_w_0().child(self.filter.clone())),
            )
            .children(container)
            .child(
                toggle("follow", "Follow", self.follow).on_click(cx.listener(|this, _, _, cx| {
                    this.follow = !this.follow;
                    if this.follow {
                        this.scroll_to_end();
                    }
                    cx.notify();
                })),
            )
            .child(
                toggle("wrap", "Wrap", self.wrap).on_click(cx.listener(|this, _, _, cx| {
                    this.wrap = !this.wrap;
                    this.lay_out();
                    cx.notify();
                })),
            )
            .child(
                toggle("times", "Timestamps", self.timestamps).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.timestamps = !this.timestamps;
                        this.lay_out();
                        cx.notify();
                    },
                )),
            )
            .child(
                toggle("previous", "Previous run", self.query.previous).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.query.previous = !this.query.previous;
                        this.restart(cx);
                    },
                )),
            )
            .child(
                div()
                    .flex_none()
                    .ml_auto()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(match self.needle.is_empty() {
                        true => format!("{count} lines"),
                        false => format!("{count} of {} lines", self.lines.len()),
                    })
                    .child(
                        IconButton::new("save", IconName::Download, "Save these lines to a file")
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    )
                    .child(
                        IconButton::new("copy", IconName::Copy, "Copy these lines").on_click(
                            cx.listener(|this, _, _, cx| {
                                let text: Vec<_> = this
                                    .matching
                                    .iter()
                                    .filter_map(|matched| this.line(matched.line))
                                    .map(|line| line.log.text.as_str())
                                    .collect();
                                cx.write_to_clipboard(ClipboardItem::new_string(text.join("\n")));
                            }),
                        ),
                    ),
            );
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .children(
                self.error
                    .as_ref()
                    .map(|error| banner(Tone::Error, error.message.clone())),
            )
            .child(if count == 0 {
                empty(match (self.lines.is_empty(), self.query.previous) {
                    (false, _) => "No lines match the filter.",
                    (true, true) => "No logs from a previous run.",
                    (true, false) => "No logs yet.",
                })
                .into_any_element()
            } else {
                div()
                    .id("lines")
                    .track_focus(&self.lines_focus)
                    .key_context("Logs")
                    .on_action(cx.listener(Self::copy))
                    .on_action(cx.listener(Self::select_all))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::context_menu))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    .cursor_text()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .font_family(theme::MONO)
                    .text_size(px(FONT_SIZE))
                    // Scrolling back is how people ask for the text to hold still.
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                        if this.follow && event.delta.pixel_delta(px(LINE_HEIGHT)).y > px(0.) {
                            this.follow = false;
                            cx.notify();
                        }
                    }))
                    .child(measure)
                    .child(
                        uniform_list("log", self.visible_rows(), cx.processor(Self::render_rows))
                            .track_scroll(&self.scroll)
                            .one_way_scroll()
                            .with_horizontal_sizing_behavior(
                                gpui::ListHorizontalSizingBehavior::Unconstrained,
                            )
                            .size_full(),
                    )
                    .child(scrollbar(
                        &self.scroll.0.borrow().base_handle,
                        &self.scrollbars[0],
                        gpui::Axis::Vertical,
                    ))
                    .child(scrollbar(
                        &self.scroll.0.borrow().base_handle,
                        &self.scrollbars[1],
                        gpui::Axis::Horizontal,
                    ))
                    .into_any_element()
            })
    }
}

/// A line as a file keeps it: the time in UTC to the millisecond, so that files from different
/// places sort together, then the pod, then the text.
fn saved_line(log: &LogLine, timestamps: bool, many_pods: bool) -> String {
    let mut text = String::new();
    let time = log.time.filter(|_| timestamps);
    if let Some(time) = time.and_then(|time| jiff::Timestamp::from_millisecond(time).ok()) {
        text += &format!("{time:.3} ");
    }
    if many_pods {
        text += &format!("{} ", log.pod);
    }
    text + &log.text
}

/// Whether `haystack` contains `needle`, which is lowercase, ignoring case. Logs are filtered on
/// every keystroke, so the usual ASCII needle is compared in place rather than lowercasing every
/// line.
fn contains_ignoring_case(haystack: &str, needle: &str) -> bool {
    if !needle.is_ascii() {
        return haystack.to_lowercase().contains(needle);
    }
    let needle = needle.as_bytes();
    needle.is_empty()
        || haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_lines_carry_what_is_shown() {
        let log = LogLine {
            pod: "web-1".into(),
            container: "web".into(),
            time: Some(1_766_134_411_007),
            text: "started".into(),
        };
        assert_eq!(saved_line(&log, false, false), "started");
        assert_eq!(saved_line(&log, false, true), "web-1 started");
        assert_eq!(
            saved_line(&log, true, true),
            "2025-12-19T08:53:31.007Z web-1 started"
        );
    }

    #[test]
    fn recognises_levels() {
        for line in [
            "level=error msg=x",
            "{\"level\":\"error\",\"msg\":\"x\"}",
            "2026-01-01 ERROR something",
            "[error] 12#12: upstream",
            "E0102 12:00:00.1 1 main.go:1] no",
        ] {
            assert_eq!(level_color(line), theme::error(), "{line}");
        }
        for line in [
            "level=info errors=0",
            "Everything is fine",
            "level=info error=\"\"",
            "{\"level\":\"info\",\"error\":null}",
        ] {
            assert_eq!(level_color(line), theme::text(), "{line}");
        }
        assert_eq!(level_color("WARN disk"), theme::warning());
    }

    #[test]
    fn filters_ignoring_case() {
        assert!(contains_ignoring_case("GET /Healthz 200", "healthz"));
        assert!(contains_ignoring_case("anything", ""));
        assert!(!contains_ignoring_case("short", "much longer"));
        assert!(contains_ignoring_case("Straße gesperrt", "straße"));
        assert!(!contains_ignoring_case("level=info", "error"));
    }

    #[test]
    fn finds_words() {
        let text = "GET /api/v1/pods 200 in 3ms";
        assert_eq!(&text[word_around(text, 6)], "/api/v1/pods");
        assert_eq!(&text[word_around(text, 0)], "GET");
        assert_eq!(&text[word_around(text, text.len())], "3ms");
        assert_eq!(word_around(text, 3), 0..3);
    }

    #[test]
    fn runs_cover_the_line() {
        let text = "ERROR disk full";
        let spans = [Span {
            range: 0..5,
            emphasis: Emphasis {
                bold: true,
                ..Emphasis::default()
            },
        }];
        let runs = runs(0..text.len(), &spans, Some(3..9), theme::text());
        let lengths: Vec<_> = runs.iter().map(|run| run.len).collect();
        assert_eq!(lengths, [3, 2, 4, 6]);
        assert_eq!(runs[1].font.weight, FontWeight::BOLD);
        assert!(runs[1].background_color.is_some());
        assert!(runs[3].background_color.is_none());
        assert!(super::runs(0..0, &[], None, theme::text()).is_empty());
        // The second of two rows, with the selection reaching in from the first.
        let second = super::runs(6..text.len(), &spans, Some(3..9), theme::text());
        let lengths: Vec<_> = second.iter().map(|run| run.len).collect();
        assert_eq!(lengths, [3, 6]);
        assert!(second[0].background_color.is_some());
    }

    #[test]
    fn splits_lines_into_rows() {
        let split = |text: &str, columns| {
            let line = Line::new(LogLine {
                pod: "".into(),
                container: "".into(),
                time: None,
                text: text.into(),
            });
            let parts: Vec<_> = rows(&line.log.text, columns)
                .map(|row| line.log.text[row].to_string())
                .collect();
            assert_eq!(parts.len(), line.row_count(Some(columns)), "{text}");
            parts
        };
        assert_eq!(split("", 4), [""]);
        assert_eq!(split("abcd", 4), ["abcd"]);
        assert_eq!(split("abcdefghi", 4), ["abcd", "efgh", "i"]);
        assert_eq!(split("āēīōū", 4), ["āēīō", "ū"]);
        // Two columns each, so a row holds one and leaves a gap.
        assert_eq!(split("日本語", 3), ["日", "本", "語"]);
        assert_eq!(split("a\tb", 8), ["a       ", "b"]);
    }

    #[test]
    fn finds_the_nearest_character() {
        assert_eq!(offset_at("abc", 0.4), 0);
        assert_eq!(offset_at("abc", 0.6), 1);
        assert_eq!(offset_at("abc", 9.), 3);
        assert_eq!(offset_at("日b", 1.4), 3);
    }
}
