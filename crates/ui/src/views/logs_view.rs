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

actions!(logs, [Copy, SelectAll]);

pub fn bind_keys(cx: &mut App) {
    let bindings: Vec<(&str, Box<dyn gpui::Action>)> = if cfg!(target_os = "macos") {
        vec![("cmd-c", Box::new(Copy)), ("cmd-a", Box::new(SelectAll))]
    } else {
        vec![("ctrl-c", Box::new(Copy)), ("ctrl-a", Box::new(SelectAll))]
    };
    editor::bind(cx, Some("Logs"), bindings);
}

/// A line as shown: its text without escape codes, and how its parts are drawn.
struct Line {
    log: LogLine,
    spans: Vec<Span>,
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
    /// Positions of matching lines, counted from the first line ever received.
    matching: VecDeque<usize>,
    dropped: usize,
    /// The length of the text of every line kept.
    bytes: usize,
    filter: Entity<Editor>,
    needle: String,
    timestamps: bool,
    follow: bool,
    error: Option<ServiceError>,
    scroll: UniformListScrollHandle,
    scrollbars: [ScrollbarState; 2],
    stream: Task<()>,
    /// Where the selection started, and where it has got to.
    selection: Option<(Position, Position)>,
    selecting: bool,
    /// Where the text of each line drawn last starts, to find what the mouse is over.
    drawn: Rc<RefCell<Vec<(usize, Bounds<Pixels>)>>>,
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
            dropped: 0,
            bytes: 0,
            filter,
            needle: String::new(),
            timestamps: false,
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
                for mut log in lines {
                    let spans = ansi::strip(&mut log.text);
                    let line = Line { log, spans };
                    if self.matches(&line) {
                        self.matching.push_back(self.dropped + self.lines.len());
                    }
                    self.bytes += line.log.text.len();
                    self.lines.push_back(line);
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
                    .is_some_and(|index| *index < self.dropped)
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
        if let Some(last) = self.matching.len().checked_sub(1) {
            self.scroll.scroll_to_item(last, ScrollStrategy::Bottom);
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
            let matching = std::mem::take(&mut self.matching);
            self.matching = matching
                .into_iter()
                .filter(|absolute| self.line(*absolute).is_some_and(|line| self.matches(line)))
                .collect();
            if self.follow {
                self.scroll_to_end();
            }
        } else {
            self.refilter();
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
        let line = self.line(*self.matching.get(index)?)?;
        Some(&line.log.text)
    }

    fn line(&self, absolute: usize) -> Option<&Line> {
        self.lines.get(absolute.checked_sub(self.dropped)?)
    }

    /// The place under the mouse, going by the lines drawn last. Above or below them, the
    /// nearest line drawn.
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
        let (line, bounds) = drawn.iter().min_by_key(|(_, bounds)| distance(bounds))?;
        let text = &self.line(*line)?.log.text;
        let column = ((point.x - bounds.left()) / self.advance).round().max(0.) as usize;
        let offset = text
            .char_indices()
            .nth(column)
            .map_or(text.len(), |(at, _)| at);
        Some(Position {
            line: *line,
            offset,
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
            .filter(|absolute| (start.line..=end.line).contains(absolute))
            .filter_map(|absolute| {
                let text = &self.line(*absolute)?.log.text;
                let from = if *absolute == start.line {
                    start.offset
                } else {
                    0
                };
                let to = if *absolute == end.line {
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
        let length = self.line(*last).map_or(0, |line| line.log.text.len());
        self.selection = Some((
            Position {
                line: *first,
                offset: 0,
            },
            Position {
                line: *last,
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
        let lines = self.matching.iter().filter_map(|index| self.line(*index));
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

    fn refilter(&mut self) {
        self.matching = (0..self.lines.len())
            .filter(|index| self.matches(&self.lines[*index]))
            .map(|index| index + self.dropped)
            .collect();
        if self.follow {
            self.scroll_to_end();
        }
    }

    fn render_lines(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<impl IntoElement + use<>> {
        let many_pods = !self.query.object.kind.is("", "pods");
        range
            .filter_map(|index| {
                let absolute = *self.matching.get(index)?;
                let Line { log: line, spans } = self.line(absolute)?;
                let time = line.time.filter(|_| self.timestamps);
                let selected = self.selected_in(absolute, line.text.len());
                let text = StyledText::new(SharedString::from(line.text.clone())).with_runs(runs(
                    &line.text,
                    spans,
                    selected,
                    level_color(&line.text),
                ));
                let drawn = self.drawn.clone();
                Some(
                    div()
                        .h(px(LINE_HEIGHT))
                        .px_4()
                        .flex()
                        .items_center()
                        .gap_3()
                        .whitespace_nowrap()
                        .children(time.map(|time| {
                            div().flex_none().text_color(theme::faint()).child(format!(
                                "{}.{:03}",
                                format(time.div_euclid(1000), "%H:%M:%S"),
                                time.rem_euclid(1000)
                            ))
                        }))
                        .when(many_pods, |this| {
                            this.child(
                                div()
                                    .flex_none()
                                    .text_color(theme::folder())
                                    .child(line.pod.to_string()),
                            )
                        })
                        .child(
                            div()
                                .debug_selector(move || format!("log text {index}"))
                                .relative()
                                .h_full()
                                .flex()
                                .items_center()
                                .child(text)
                                .child(
                                    canvas(
                                        move |bounds, _, _| {
                                            drawn.borrow_mut().push((absolute, bounds));
                                        },
                                        |_, _, _, _| {},
                                    )
                                    .absolute()
                                    .size_full(),
                                ),
                        ),
                )
            })
            .collect()
    }
}

/// The runs to draw a line with: its own colours where it has them, the colour for its level
/// elsewhere, and the selection behind.
fn runs(text: &str, spans: &[Span], selected: Option<Range<usize>>, color: Hsla) -> Vec<TextRun> {
    let mut cuts = vec![0, text.len()];
    for span in spans {
        cuts.extend([span.range.start, span.range.end]);
    }
    if let Some(selected) = &selected {
        cuts.extend([selected.start, selected.end]);
    }
    cuts.retain(|cut| *cut <= text.len());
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
        let bar = div()
            .flex_none()
            .h(px(40.))
            .px_4()
            .flex()
            .items_center()
            .gap_4()
            .border_b_1()
            .border_color(theme::border())
            .text_size(px(12.))
            .text_color(theme::muted())
            .child(
                div()
                    .flex_1()
                    .max_w(px(360.))
                    .min_w(px(80.))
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
                toggle("times", "Timestamps", self.timestamps).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.timestamps = !this.timestamps;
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
            .child(div().flex_1())
            .child(match self.needle.is_empty() {
                true => format!("{count} lines"),
                false => format!("{count} of {} lines", self.lines.len()),
            })
            .child(
                IconButton::new("save", IconName::Download, "Save these lines to a file")
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            )
            .child(
                IconButton::new("copy", IconName::Copy, "Copy these lines").on_click(cx.listener(
                    |this, _, _, cx| {
                        let text: Vec<_> = this
                            .matching
                            .iter()
                            .filter_map(|index| this.line(*index))
                            .map(|line| line.log.text.as_str())
                            .collect();
                        cx.write_to_clipboard(ClipboardItem::new_string(text.join("\n")));
                    },
                )),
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
                    .child(
                        uniform_list("log", count, cx.processor(Self::render_lines))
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
        let runs = runs(text, &spans, Some(3..9), theme::text());
        let lengths: Vec<_> = runs.iter().map(|run| run.len).collect();
        assert_eq!(lengths, [3, 2, 4, 6]);
        assert_eq!(runs[1].font.weight, FontWeight::BOLD);
        assert!(runs[1].background_color.is_some());
        assert!(runs[3].background_color.is_none());
        assert!(super::runs("", &[], None, theme::text()).is_empty());
    }
}
