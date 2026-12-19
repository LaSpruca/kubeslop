use std::ops::Range;

use futures::StreamExt as _;
use gpui::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, Entity, EntityInputHandler,
    FocusHandle, Focusable, Font, FontStyle, FontWeight, Hsla, IntoElement, KeyDownEvent,
    Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent, NoAction, OperatingSystem,
    ParentElement, Pixels, Point, Render, ScrollEvent, StrikethroughStyle, Styled, StyledText,
    Task, TextRun, UTF16Selection, UnderlineStyle, Window, actions, canvas, div, point, prelude::*,
    px, size,
};
use services_api::{Event, ObjectRef, Request, Topic};

use super::object_view::running_pods;

#[cfg(feature = "ghostty")]
mod ghostty_emulator;
#[cfg(not(feature = "ghostty"))]
mod replies;
#[cfg(not(feature = "ghostty"))]
mod vt100_emulator;

#[cfg(feature = "ghostty")]
use ghostty_emulator::Emulator;
#[cfg(not(feature = "ghostty"))]
use vt100_emulator::Emulator;

use crate::{
    assets::IconName,
    components::{Button, MenuItem},
    overlays,
    stores::{AppState, resources::ResourceList},
    theme,
    time::now_ms,
};

actions!(terminal, [Copy, Paste]);

const FONT_SIZE: Pixels = px(13.);
const LINE_HEIGHT: Pixels = px(18.);
const PADDING: Pixels = px(10.);
/// Each line kept costs a full row of 32-byte cells: 6 KB at 200 columns.
const SCROLLBACK: usize = 2000;

/// One character on screen, as either terminal core describes it.
struct Cell<'a> {
    text: &'a str,
    /// `None` for the theme's own colours.
    color: Option<Hsla>,
    background: Option<Hsla>,
    bold: bool,
    italic: bool,
    faint: bool,
    inverse: bool,
    underline: bool,
    strikethrough: bool,
}

/// A shell in a running container, or on a node.
pub struct TerminalView {
    /// The pod, or the node.
    pod: ObjectRef,
    /// For a workload's shell, its pods, to choose between.
    pods: Option<Entity<ResourceList>>,
    containers: Vec<String>,
    container: Option<String>,
    session: String,
    terminal: Emulator,
    /// Whether the terminal has the light theme's colours.
    light: bool,
    bounds: Bounds<Pixels>,
    cell_width: Pixels,
    scroll: f32,
    selection: Option<((u16, u16), (u16, u16))>,
    ended: Option<String>,
    /// What an input method has composed so far. The shell gets it once it is finished.
    composing: String,
    focus_handle: FocusHandle,
    stream: Task<()>,
}

pub fn bind_keys(cx: &mut App) {
    // Asked at run time rather than built in, because the browser can be on any system.
    let mac = cx.platform_info().os == OperatingSystem::Mac;
    let (copy, paste) = match mac {
        true => ("cmd-c", "cmd-v"),
        false => ("ctrl-shift-c", "ctrl-shift-v"),
    };
    let mut bindings: Vec<(&str, Box<dyn gpui::Action>)> = vec![(copy, Box::new(Copy))];
    // A browser hands over what is pasted only when the page leaves these keys to it.
    if !cfg!(target_family = "wasm") {
        bindings.push((paste, Box::new(Paste)));
    }
    // Shells have their own uses for these.
    if !mac {
        for key in ["ctrl-k", "ctrl-w", "ctrl-q", "ctrl-s"] {
            bindings.push((key, Box::new(NoAction)));
        }
    }
    editor::bind(cx, Some("Terminal"), bindings);
}

impl TerminalView {
    pub fn new(
        pod: ObjectRef,
        containers: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let text_system = window.text_system();
        let font_id = text_system.resolve_font(&gpui::font(theme::MONO));
        let cell_width = text_system
            .advance(font_id, FONT_SIZE, 'm')
            .map_or(FONT_SIZE * 0.6, |advance| advance.width);
        let mut view = Self {
            pod,
            pods: None,
            container: containers.first().cloned(),
            containers,
            session: String::new(),
            terminal: Emulator::new(24, 80, SCROLLBACK),
            light: theme::is_light(),
            bounds: Bounds::default(),
            cell_width,
            scroll: 0.,
            selection: None,
            ended: None,
            composing: String::new(),
            focus_handle: cx.focus_handle(),
            stream: Task::ready(()),
        };
        view.start(cx);
        view
    }

    pub fn with_pods(mut self, pods: Entity<ResourceList>) -> Self {
        self.pods = Some(pods);
        self
    }

    #[cfg(test)]
    pub fn pod(&self) -> &ObjectRef {
        &self.pod
    }

    #[cfg(test)]
    pub fn contents(&self) -> String {
        self.terminal.contents()
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let (rows, columns) = self.terminal.size();
        self.terminal = Emulator::new(rows, columns, SCROLLBACK);
        self.light = theme::is_light();
        self.ended = None;
        self.selection = None;
        self.session = format!("{}-{}", cx.entity_id(), now_ms());
        let state = AppState::get(cx);
        let topic = match self.pod.kind.is("", "nodes") {
            true => Topic::NodeShell {
                session: self.session.clone(),
                context: self.pod.context.clone(),
                node: self.pod.name.to_string(),
                image: state.settings.read(cx).get().node_shell_image.clone(),
            },
            false => Topic::Shell {
                session: self.session.clone(),
                context: self.pod.context.clone(),
                namespace: self.pod.namespace.to_string(),
                pod: self.pod.name.to_string(),
                container: self.container.clone(),
            },
        };
        let mut events = state.services.subscribe(topic);
        self.send_size(cx);
        self.stream = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update(cx, |this, cx| this.receive(event, cx)).is_err() {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.ended.get_or_insert_with(|| "The session ended".into());
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn receive(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::ShellOutput(data) => {
                let replies = self.terminal.process(&data);
                if !replies.is_empty() {
                    // Answers are not typing, so they leave the scroll position and selection be.
                    self.request(
                        Request::ShellInput {
                            session: self.session.clone(),
                            data: replies,
                        },
                        cx,
                    );
                }
            }
            Event::ShellExited(reason) => {
                self.ended = Some(reason.unwrap_or_else(|| "The session ended".into()));
            }
            Event::Failed(error) => self.ended = Some(error.message),
            _ => return,
        }
        cx.notify();
    }

    fn request(&self, request: Request, cx: &mut Context<Self>) {
        let sent = AppState::get(cx).services.request(request);
        cx.spawn(async move |_, _| {
            if let Err(error) = sent.await {
                log::warn!("the shell did not take input: {error}");
            }
        })
        .detach();
    }

    fn send(&mut self, data: Vec<u8>, cx: &mut Context<Self>) {
        if self.ended.is_some() || data.is_empty() {
            return;
        }
        self.scroll = 0.;
        self.terminal.scroll_back(0);
        self.selection = None;
        self.request(
            Request::ShellInput {
                session: self.session.clone(),
                data,
            },
            cx,
        );
        cx.notify();
    }

    fn send_size(&self, cx: &mut Context<Self>) {
        let (rows, columns) = self.terminal.size();
        self.request(
            Request::ShellResize {
                session: self.session.clone(),
                columns,
                rows,
            },
            cx,
        );
    }

    fn fit(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        self.bounds = bounds;
        let rows = (bounds.size.height / LINE_HEIGHT).floor().clamp(2., 500.) as u16;
        let columns = (bounds.size.width / self.cell_width)
            .floor()
            .clamp(10., 1000.) as u16;
        if (rows, columns) != self.terminal.size() {
            self.terminal.resize(
                rows,
                columns,
                (self.cell_width / px(1.)) as u32,
                (LINE_HEIGHT / px(1.)) as u32,
            );
            self.selection = None;
            self.send_size(cx);
            cx.notify();
        }
    }

    fn cell_at(&self, position: Point<Pixels>) -> (u16, u16) {
        let (rows, columns) = self.terminal.size();
        let offset = position - self.bounds.origin;
        let row = (offset.y / LINE_HEIGHT)
            .floor()
            .clamp(0., f32::from(rows - 1));
        let column = (offset.x / self.cell_width)
            .round()
            .clamp(0., f32::from(columns));
        (row as u16, column as u16)
    }

    /// Keys that type text are left alone here and arrive through the input handler, which also
    /// knows about dead keys and input methods.
    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.composing.is_empty() {
            return;
        }
        // Left to the browser, which pastes through the input handler. Sent on, it would be Ctrl V.
        let Keystroke { key, modifiers, .. } = &event.keystroke;
        if cfg!(target_family = "wasm") && modifiers.control && modifiers.shift && key == "v" {
            return;
        }
        let data = key_bytes(&event.keystroke, self.terminal.application_cursor());
        if let Some(data) = data {
            cx.stop_propagation();
            self.send(data, cx);
        }
    }

    fn cursor_offset(&self) -> Point<Pixels> {
        let (row, column) = self.terminal.cursor_position();
        point(
            self.cell_width * f32::from(column),
            LINE_HEIGHT * f32::from(row),
        )
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if let Some((start, end)) = self
            .selection
            .map(ordered)
            .filter(|(start, end)| start != end)
        {
            let text = self.terminal.text_between(start, end);
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// Copy and Paste, which the keys also do.
    fn context_menu(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        window.focus(&self.focus_handle, cx);
        let selected = self.selection.is_some_and(|(start, end)| start != end);
        let clipboard = editor::may_paste(cx);
        let focus = &self.focus_handle;
        let items = vec![
            overlays::command("Copy", Box::new(Copy), selected, focus, window, cx),
            overlays::command("Paste", Box::new(Paste), clipboard, focus, window, cx),
        ];
        overlays::show_menu(items, event.position, window, cx);
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let later = move |text: String, cx: &mut App| {
            this.update(cx, |this, cx| this.paste(&text, cx)).ok();
        };
        if let Some(text) = editor::read_clipboard_text(cx, later) {
            self.paste(&text, cx);
        }
    }

    fn paste(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        let data = if self.terminal.bracketed_paste() {
            // An escape in the text could otherwise end the paste early and run the rest.
            format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', ""))
        } else {
            text
        };
        self.send(data.into_bytes(), cx);
    }

    fn render_lines(&mut self, focused: bool) -> Vec<StyledText> {
        let (rows, _) = self.terminal.size();
        let cursor = (self.scroll == 0. && self.ended.is_none())
            .then(|| self.terminal.cursor())
            .flatten();
        let selection = self.selection.map(ordered);
        let mut lines: Vec<(String, Vec<TextRun>)> =
            (0..rows).map(|_| Default::default()).collect();
        self.terminal.for_each_cell(|row, column, cell| {
            let Some((text, runs)) = lines.get_mut(usize::from(row)) else {
                return;
            };
            let mut color = cell.color.unwrap_or_else(theme::text);
            let mut background = cell.background;
            if cell.inverse {
                let under = background.unwrap_or_else(theme::background);
                background = Some(color);
                color = under;
            }
            if cell.faint {
                color = color.opacity(0.6);
            }
            if selection.is_some_and(|(start, end)| (start..end).contains(&(row, column))) {
                background = Some(theme::accent().opacity(0.35));
            }
            if cursor == Some((row, column)) {
                if focused {
                    (color, background) = (theme::background(), Some(theme::text()));
                } else {
                    background = Some(theme::faint());
                }
            }
            let run = TextRun {
                len: cell.text.len(),
                font: Font {
                    weight: if cell.bold {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    },
                    style: if cell.italic {
                        FontStyle::Italic
                    } else {
                        FontStyle::Normal
                    },
                    ..gpui::font(theme::MONO)
                },
                color,
                background_color: background,
                underline: cell.underline.then(|| UnderlineStyle {
                    thickness: px(1.),
                    ..UnderlineStyle::default()
                }),
                strikethrough: cell.strikethrough.then(|| StrikethroughStyle {
                    thickness: px(1.),
                    ..StrikethroughStyle::default()
                }),
            };
            text.push_str(cell.text);
            match runs.last_mut() {
                Some(last)
                    if last.font == run.font
                        && last.color == run.color
                        && last.background_color == run.background_color
                        && last.underline == run.underline
                        && last.strikethrough == run.strikethrough =>
                {
                    last.len += run.len
                }
                _ => runs.push(run),
            }
        });
        lines
            .into_iter()
            .map(|(text, runs)| StyledText::new(text).with_runs(runs))
            .collect()
    }
}

fn ordered(selection: ((u16, u16), (u16, u16))) -> ((u16, u16), (u16, u16)) {
    let (a, b) = selection;
    (a.min(b), a.max(b))
}

/// What a real terminal would send for a key.
fn key_bytes(keystroke: &Keystroke, application_cursor: bool) -> Option<Vec<u8>> {
    let modifiers = keystroke.modifiers;
    if modifiers.platform {
        return None;
    }
    let code = 1
        + u8::from(modifiers.shift)
        + 2 * u8::from(modifiers.alt)
        + 4 * u8::from(modifiers.control);
    let cursor = |letter: char| match (code, application_cursor) {
        (1, true) => format!("\x1bO{letter}"),
        (1, false) => format!("\x1b[{letter}"),
        _ => format!("\x1b[1;{code}{letter}"),
    };
    let tilde = |number: u8| match code {
        1 => format!("\x1b[{number}~"),
        _ => format!("\x1b[{number};{code}~"),
    };
    let text = match keystroke.key.as_str() {
        "enter" if modifiers.alt => "\x1b\r".into(),
        "enter" => "\r".into(),
        "tab" if modifiers.shift => "\x1b[Z".into(),
        "tab" => "\t".into(),
        "escape" => "\x1b".into(),
        "backspace" if modifiers.alt => "\x1b\x7f".into(),
        "backspace" if modifiers.control => "\x08".into(),
        "backspace" => "\x7f".into(),
        "up" => cursor('A'),
        "down" => cursor('B'),
        "right" => cursor('C'),
        "left" => cursor('D'),
        "home" => cursor('H'),
        "end" => cursor('F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => "\x1bOP".into(),
        "f2" => "\x1bOQ".into(),
        "f3" => "\x1bOR".into(),
        "f4" => "\x1bOS".into(),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        "space" if modifiers.control => "\0".into(),
        key if modifiers.control && !modifiers.alt => {
            let byte = *key.as_bytes().first().filter(|_| key.len() == 1)?;
            return match byte {
                b'a'..=b'z' => Some(vec![byte - b'a' + 1]),
                b'[' | b'\\' | b']' => Some(vec![byte - b'[' + 27]),
                _ => None,
            };
        }
        // On a Mac the option key types symbols; elsewhere alt is a prefix.
        key if modifiers.alt && !cfg!(target_os = "macos") && key.chars().count() == 1 => {
            format!("\x1b{key}")
        }
        _ => return None,
    };
    Some(text.into_bytes())
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        // Input methods need a caret to be told where to show themselves.
        let end = self.composing.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.composing.is_empty()).then(|| 0..self.composing.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.composing.clear();
        cx.notify();
    }

    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste(&text, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing.clear();
        self.send(text.replace('\n', "\r").into_bytes(), cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing = text.into();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(Bounds::new(
            self.bounds.origin + self.cursor_offset(),
            size(self.cell_width, LINE_HEIGHT),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.light != theme::is_light() {
            self.light = theme::is_light();
            self.terminal.recolor();
        }
        let focused = self.focus_handle.is_focused(window);
        let lines = self.render_lines(focused);
        let this = cx.entity();
        let (focus, input) = (self.focus_handle.clone(), this.clone());
        let measure = canvas(
            move |bounds, window, cx| {
                // Resizing changes what is being drawn, so it waits for the next frame.
                let this = this.clone();
                window.defer(cx, move |_, cx| {
                    this.update(cx, |this, cx| this.fit(bounds, cx))
                });
            },
            move |bounds, _, window, cx| {
                window.handle_input(&focus, ElementInputHandler::new(bounds, input.clone()), cx)
            },
        )
        .absolute()
        .size_full();
        let picker = (self.containers.len() > 1).then(|| {
            let this = cx.entity();
            let names = self.containers.clone();
            let current = self.container.clone();
            Button::new("container", current.clone().unwrap_or_default())
                .icon(IconName::ChevronDown)
                .tooltip("Open a shell in another container")
                .on_click(move |event, window, cx| {
                    let items = names
                        .iter()
                        .map(|name| {
                            let (this, name) = (this.clone(), name.clone());
                            let on = current.as_ref() == Some(&name);
                            MenuItem::new(name.clone(), IconName::Workloads, move |_, cx| {
                                this.update(cx, |this, cx| {
                                    this.container = Some(name.clone());
                                    this.start(cx);
                                })
                            })
                            .checked(on)
                        })
                        .collect();
                    overlays::show_menu(items, event.position(), window, cx);
                })
        });
        let pod_picker = self.pods.clone().map(|pods| {
            let this = cx.entity();
            let current = self.pod.clone();
            Button::new("pod", current.name.to_string())
                .icon(IconName::ChevronDown)
                .tooltip("Open a shell in another pod")
                .on_click(move |event, window, cx| {
                    let items = running_pods(&pods, cx)
                        .into_iter()
                        .map(|pod| {
                            let this = this.clone();
                            let on = pod == current;
                            MenuItem::new(
                                pod.name.to_string(),
                                IconName::Workloads,
                                move |_, cx| {
                                    this.update(cx, |this, cx| {
                                        this.pod = pod.clone();
                                        this.start(cx);
                                    })
                                },
                            )
                            .checked(on)
                        })
                        .collect();
                    overlays::show_menu(items, event.position(), window, cx);
                })
        });
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("terminal")
                    .debug_selector(|| "terminal".into())
                    .key_context("Terminal")
                    .track_focus(&self.focus_handle)
                    .flex_1()
                    .min_h_0()
                    .p(PADDING)
                    .cursor_text()
                    .font_family(theme::MONO)
                    .text_size(FONT_SIZE)
                    .line_height(LINE_HEIGHT)
                    .on_action(cx.listener(|this, _: &Copy, _, cx| this.copy(cx)))
                    .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste_clipboard(cx)))
                    .on_key_down(cx.listener(Self::key_down))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus_handle, cx);
                            let at = this.cell_at(event.position);
                            this.selection = Some((at, at));
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::context_menu))
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                        if event.pressed_button == Some(MouseButton::Left) {
                            let at = this.cell_at(event.position);
                            if let Some((_, end)) = &mut this.selection
                                && *end != at
                            {
                                *end = at;
                                cx.notify();
                            }
                        }
                    }))
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                        let lines = event.delta.pixel_delta(LINE_HEIGHT).y / LINE_HEIGHT;
                        let wanted = (this.scroll + lines).max(0.);
                        // It stops at the oldest line it has.
                        let reached = this.terminal.scroll_back(wanted as usize);
                        this.scroll = if reached < wanted as usize {
                            reached as f32
                        } else {
                            wanted
                        };
                        this.selection = None;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .relative()
                            .size_full()
                            .overflow_hidden()
                            .child(measure)
                            .children(
                                lines.into_iter().map(|line| {
                                    div().h(LINE_HEIGHT).whitespace_nowrap().child(line)
                                }),
                            )
                            .when(!self.composing.is_empty(), |terminal| {
                                let at = self.cursor_offset();
                                terminal.child(
                                    div()
                                        .absolute()
                                        .left(at.x)
                                        .top(at.y)
                                        .h(LINE_HEIGHT)
                                        .whitespace_nowrap()
                                        .underline()
                                        .bg(theme::background())
                                        .child(self.composing.clone()),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top_2()
                    .right_3()
                    .flex()
                    .gap_2()
                    .children(pod_picker)
                    .children(picker),
            )
            .children(self.ended.clone().map(|reason| {
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(theme::border())
                    .text_color(theme::muted())
                    .child(div().flex_1().child(reason))
                    .child(
                        Button::new("again", "Start again")
                            .icon(IconName::Restart)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start(cx);
                                window.focus(&this.focus_handle, cx);
                            })),
                    )
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(keys: &'static str) -> Option<String> {
        let keystroke = Keystroke::parse(keys).unwrap();
        key_bytes(&keystroke, false).map(|bytes| String::from_utf8(bytes).unwrap())
    }

    #[test]
    fn sends_what_terminals_send() {
        assert_eq!(bytes("a"), None, "text comes from the input handler");
        assert_eq!(bytes("ctrl-c").as_deref(), Some("\x03"));
        assert_eq!(bytes("enter").as_deref(), Some("\r"));
        assert_eq!(bytes("up").as_deref(), Some("\x1b[A"));
        assert_eq!(bytes("ctrl-left").as_deref(), Some("\x1b[1;5D"));
        assert_eq!(bytes("shift-tab").as_deref(), Some("\x1b[Z"));
        assert_eq!(bytes("cmd-c"), None);
        let up = Keystroke::parse("up").unwrap();
        assert_eq!(key_bytes(&up, true), Some(b"\x1bOA".to_vec()));
    }
}
