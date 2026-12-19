//! A code editor for YAML and other configuration files, and the text field used everywhere else.
//!
//! Text flows one way through the layers: [`Buffer`] holds it, `syntax` parses it, `display_map`
//! decides which rows it occupies, [`Editor`] turns input into edits, and `element` draws the
//! visible rows. Knowledge of particular documents arrives through the traits in [`assist`], so
//! nothing here knows about Kubernetes.

mod actions;
mod apache;
pub mod assist;
mod buffer;
mod clipboard;
mod context_menu;
mod display_map;
mod element;
mod find;
mod input;
mod keymap;
mod language;
mod popover;
mod style;
mod syntax;

use std::{ops::Range, rc::Rc, time::Duration};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    OngoingScroll, ParentElement, Pixels, Point as ScreenPoint, Render, SharedString, Styled,
    Subscription, Task, Window, div, point, px,
};

pub use actions::*;
use assist::CompletionMenu;
pub use assist::{Assist, Completion, Diagnostic, Hover, Severity};
pub use buffer::{Buffer, Point, Selection};
pub use clipboard::{may_paste, read_clipboard_text, set_clipboard_refused_handler};
pub use context_menu::{ContextMenuEntry, ContextMenuRequest, set_context_menu_handler};
use display_map::DisplayMap;
use element::{EditorElement, PositionMap};
use find::FindState;
pub use keymap::{bind, bind_keys};
pub use language::Language;
pub use style::{EditorStyle, SyntaxColors};
use syntax::Syntax;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorEvent {
    Edited,
    SelectionChanged,
    Focused,
    Blurred,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    SingleLine,
    Full,
}

pub struct Editor {
    mode: Mode,
    focus_handle: FocusHandle,
    buffer: Buffer,
    language: Language,
    syntax: Syntax,
    parse: Option<Task<()>>,
    display_map: DisplayMap,
    soft_wrap: bool,
    selection: Selection,
    /// The column to return to when moving through shorter rows, in characters.
    goal_column: Option<usize>,
    /// Text being composed by an input method.
    marked: Option<Range<usize>>,
    /// What a mouse drag extends by: characters, words or lines.
    drag: Option<DragGranularity>,
    scroll: ScreenPoint<Pixels>,
    scroll_gesture: OngoingScroll,
    scroll_drag: Option<Pixels>,
    /// Whether the pointer is over the gutter, where fold arrows brighten.
    hovering_gutter: bool,
    reveal_caret: bool,
    read_only: bool,
    placeholder: SharedString,
    caret_visible: bool,
    blink: Option<Task<()>>,
    positions: Option<PositionMap>,
    diagnostics: Vec<Diagnostic>,
    assist: Option<Rc<dyn Assist>>,
    /// Shows suggestions as soon as the editor is focused, as a field with a list of choices does.
    suggest_on_focus: bool,
    completions: Option<CompletionMenu>,
    completion_task: Option<Task<()>>,
    hover: Option<Hover>,
    hover_task: Option<Task<()>>,
    find: Option<FindState>,
    /// The query being searched for, kept here so edits can refresh the matches.
    find_text: Option<String>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragGranularity {
    Character,
    Word { start: usize, end: usize },
    Line { start: usize, end: usize },
}

impl EventEmitter<EditorEvent> for Editor {}

impl Focusable for Editor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Editor {
    pub fn single_line(placeholder: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut editor = Self::new(Mode::SingleLine, "", window, cx);
        editor.placeholder = SharedString::from(placeholder.to_string());
        editor
    }

    pub fn yaml(text: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::code(text, Language::Yaml, window, cx)
    }

    pub fn code(
        text: &str,
        language: Language,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut editor = Self::new(Mode::Full, text, window, cx);
        editor.set_language(language, cx);
        editor
    }

    fn new(mode: Mode, text: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        let subscriptions = vec![
            cx.on_focus(&focus_handle, window, |this, _, cx| {
                this.restart_blink(cx);
                if this.suggest_on_focus {
                    this.request_completions(true, cx);
                }
                cx.emit(EditorEvent::Focused);
            }),
            cx.on_blur(&focus_handle, window, |this, _, cx| {
                this.blink = None;
                this.marked = None;
                this.dismiss_popovers();
                cx.emit(EditorEvent::Blurred);
                cx.notify();
            }),
        ];
        let buffer = Buffer::new(text);
        let display_map = DisplayMap::new(&buffer, None);
        let mut editor = Self {
            mode,
            focus_handle,
            buffer,
            language: Language::Yaml,
            syntax: Syntax::default(),
            parse: None,
            display_map,
            soft_wrap: mode == Mode::Full,
            selection: Selection::default(),
            goal_column: None,
            marked: None,
            drag: None,
            scroll: point(px(0.), px(0.)),
            scroll_gesture: OngoingScroll::default(),
            scroll_drag: None,
            hovering_gutter: false,
            reveal_caret: false,
            read_only: false,
            placeholder: SharedString::default(),
            caret_visible: true,
            blink: None,
            positions: None,
            diagnostics: Vec::new(),
            assist: None,
            suggest_on_focus: false,
            completions: None,
            completion_task: None,
            hover: None,
            hover_task: None,
            find: None,
            find_text: None,
            _subscriptions: subscriptions,
        };
        editor.reparse(cx);
        editor
    }

    pub fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    pub fn text(&self) -> String {
        self.buffer.text().to_string()
    }

    /// Whether the text is exactly `text`, compared without copying it out.
    pub fn text_is(&self, text: &str) -> bool {
        *self.buffer.text() == text
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn selection(&self) -> Selection {
        self.selection
    }

    pub fn caret(&self) -> usize {
        self.selection.head
    }

    pub fn language(&self) -> Language {
        self.language
    }

    /// Changes how the text is coloured, folded, commented and indented. The text stays as it is.
    pub fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        if self.language == language {
            return;
        }
        self.language = language;
        self.syntax = Syntax::new(language);
        self.parse = None;
        self.display_map.unfold_all();
        self.reparse(cx);
        cx.notify();
    }

    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        self.read_only = read_only;
        cx.notify();
    }

    pub fn set_assist(&mut self, assist: Rc<dyn Assist>) {
        self.assist = Some(assist);
    }

    pub fn set_suggest_on_focus(&mut self, suggest: bool) {
        self.suggest_on_focus = suggest;
    }

    /// Where `offset` is drawn, for tests that click on text.
    #[doc(hidden)]
    pub fn caret_position(&self, offset: usize) -> Option<ScreenPoint<Pixels>> {
        let positions = self.positions.as_ref()?;
        Some(positions.caret_bounds(self, offset)?.center())
    }

    /// The suggestions on show, for tests of views that give an editor some.
    #[doc(hidden)]
    pub fn suggestions(&self) -> Vec<SharedString> {
        let items = self.completions.iter().flat_map(|menu| &menu.items);
        items.map(|item| item.label.clone()).collect()
    }

    pub fn set_diagnostics(&mut self, diagnostics: Vec<Diagnostic>, cx: &mut Context<Self>) {
        if self.diagnostics != diagnostics {
            self.diagnostics = diagnostics;
            cx.notify();
        }
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Replaces everything and forgets the history, as when loading another document.
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.buffer = Buffer::new(text);
        self.display_map = DisplayMap::new(&self.buffer, None);
        self.syntax = Syntax::new(self.language);
        self.parse = None;
        self.marked = None;
        self.diagnostics.clear();
        self.dismiss_popovers();
        let end = match self.mode {
            Mode::SingleLine => self.buffer.len(),
            Mode::Full => self.buffer.floor(self.selection.head),
        };
        self.selection = Selection::caret(end);
        self.reparse(cx);
        self.refresh_find();
        cx.emit(EditorEvent::Edited);
        cx.notify();
    }

    /// Replaces a range as one undoable step and puts the caret after it.
    pub fn replace(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let range = self.buffer.floor(range.start)..self.buffer.floor(range.end);
        self.edit(range, text, false, cx);
    }

    /// Brings a position into view and selects it.
    pub fn go_to(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let tail = self.buffer.floor(range.start);
        let head = self.buffer.floor(range.end);
        self.select(Selection { tail, head }, cx);
    }

    fn edit(&mut self, range: Range<usize>, text: &str, groupable: bool, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let text = match self.mode {
            Mode::SingleLine => text.replace(['\n', '\r'], " "),
            // YAML can't be indented with tabs; other files keep theirs, as a Makefile must.
            Mode::Full if self.language == Language::Yaml => {
                text.replace("\r\n", "\n").replace('\t', "  ")
            }
            Mode::Full => text.replace("\r\n", "\n"),
        };
        let after = Selection::caret(range.start + text.len());
        let edit = self
            .buffer
            .edit(range, &text, self.selection, after, groupable);
        self.display_map.edit(&self.buffer, &edit);
        self.syntax.interpolate(&edit);
        for diagnostic in &mut self.diagnostics {
            diagnostic.range =
                edit.adjust(diagnostic.range.start)..edit.adjust(diagnostic.range.end);
        }
        self.selection = after;
        self.marked = None;
        self.did_edit(cx);
    }

    fn did_edit(&mut self, cx: &mut Context<Self>) {
        self.goal_column = None;
        self.hover = None;
        self.hover_task = None;
        self.did_move(cx);
        self.reparse(cx);
        self.refresh_find();
        cx.emit(EditorEvent::Edited);
    }

    fn did_move(&mut self, cx: &mut Context<Self>) {
        let row = self.buffer.point(self.selection.head).row;
        self.display_map.reveal(row);
        self.reveal_caret = true;
        self.restart_blink(cx);
        cx.emit(EditorEvent::SelectionChanged);
        cx.notify();
    }

    fn select(&mut self, selection: Selection, cx: &mut Context<Self>) {
        self.goal_column = None;
        self.selection = selection;
        self.completions = None;
        self.completion_task = None;
        self.did_move(cx);
    }

    fn move_head(&mut self, offset: usize, extend: bool, cx: &mut Context<Self>) {
        let tail = if extend { self.selection.tail } else { offset };
        self.select(Selection { tail, head: offset }, cx);
    }

    /// Parses off the main thread where there is one. While a parse runs, the interpolated tree
    /// keeps colours in place; if the text moved on meanwhile, it parses again.
    fn reparse(&mut self, cx: &mut Context<Self>) {
        if self.mode == Mode::SingleLine || self.parse.is_some() {
            return;
        }
        let text = self.buffer.text().clone();
        let version = self.buffer.version();
        let syntax = self.syntax.clone();
        let parsed = cx.background_spawn(async move { syntax.parse(&text) });
        self.parse = Some(cx.spawn(async move |this, cx| {
            let parsed = parsed.await;
            this.update(cx, |this, cx| {
                this.parse = None;
                if this.buffer.version() == version {
                    this.syntax = parsed;
                    cx.notify();
                } else {
                    this.reparse(cx);
                }
            })
            .ok();
        }));
    }

    fn restart_blink(&mut self, cx: &mut Context<Self>) {
        self.caret_visible = true;
        self.blink = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(530))
                    .await;
                let updated = this.update(cx, |this, cx| {
                    this.caret_visible = !this.caret_visible;
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        }));
    }

    fn dismiss_popovers(&mut self) {
        self.completions = None;
        self.completion_task = None;
        self.hover = None;
        self.hover_task = None;
    }

    fn scroll_by(&mut self, delta: ScreenPoint<Pixels>, cx: &mut Context<Self>) {
        let Some(positions) = &self.positions else {
            return;
        };
        let before = self.scroll;
        self.scroll = positions.clamp_scroll(self.scroll - delta);
        if self.scroll != before {
            self.hover = None;
            cx.notify();
        }
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let full = self.mode == Mode::Full;
        let find = self.render_find(cx);
        let popover: Option<AnyElement> = self
            .render_completions(window, cx)
            .or_else(|| self.render_hover(window, cx));
        self.register_actions(
            div()
                .relative()
                .w_full()
                .when(full, |this| this.h_full().overflow_hidden())
                .key_context(if full {
                    "Editor mode=full"
                } else {
                    "Editor mode=single"
                })
                .track_focus(&self.focus_handle),
            cx,
        )
        .child(EditorElement::new(cx.entity()))
        .children(find)
        .children(popover)
    }
}

/// Convenience for views that embed a text field.
pub fn text_field(placeholder: &str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| Editor::single_line(placeholder, window, cx))
}

#[cfg(test)]
mod tests;
