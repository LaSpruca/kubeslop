use std::{collections::VecDeque, ops::Range};

use editor::{Editor, EditorEvent};
use futures::StreamExt as _;
use gpui::{
    App, ClipboardItem, Context, Entity, FocusHandle, Focusable, Hsla, IntoElement, ParentElement,
    Render, ScrollEvent, ScrollStrategy, Styled, Task, UniformListScrollHandle, Window, div,
    prelude::*, px, uniform_list,
};
use services_api::{Event, LogLine, LogQuery, ObjectRef, ServiceError, Tone, Topic};

use crate::{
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

pub struct LogsView {
    query: LogQuery,
    containers: Vec<String>,
    lines: VecDeque<LogLine>,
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
                this.needle = filter.read(cx).text().to_lowercase();
                this.refilter();
                cx.notify();
            }
        })
        .detach();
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
                for line in lines {
                    if self.matches(&line) {
                        self.matching.push_back(self.dropped + self.lines.len());
                    }
                    self.bytes += line.text.len();
                    self.lines.push_back(line);
                }
                while self.lines.len() > LIMIT || self.bytes > LIMIT_BYTES {
                    let Some(line) = self.lines.pop_front() else {
                        break;
                    };
                    self.bytes -= line.text.len();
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

    fn matches(&self, line: &LogLine) -> bool {
        self.needle.is_empty()
            || line.text.to_lowercase().contains(&self.needle)
            || line.pod.contains(&self.needle)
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
                let line = self.lines.get(self.matching.get(index)? - self.dropped)?;
                let time = line.time.filter(|_| self.timestamps);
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
                                .text_color(level_color(&line.text))
                                .child(line.text.clone()),
                        ),
                )
            })
            .collect()
    }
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
                IconButton::new("copy", IconName::Copy, "Copy these lines").on_click(cx.listener(
                    |this, _, _, cx| {
                        let text: Vec<_> = this
                            .matching
                            .iter()
                            .filter_map(|index| this.lines.get(index - this.dropped))
                            .map(|line| line.text.as_str())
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
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .font_family(theme::MONO)
                    .text_size(px(12.))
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
