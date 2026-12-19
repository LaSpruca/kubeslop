//! Lays out and paints the visible rows, and turns mouse events into editor calls.

use std::{ops::Range, rc::Rc, time::Duration};

use gpui::{
    App, Bounds, ContentMask, Corners, CursorStyle, DispatchPhase, Element, ElementId,
    ElementInputHandler, Entity, GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels,
    Point as ScreenPoint, ScrollEvent, ShapedLine, SharedString, Style, TextAlign, TextRun,
    UnderlineStyle, Window, fill, point, px, relative, size,
};

use crate::{
    DragGranularity, Editor, Mode,
    assist::Severity,
    buffer::Selection,
    display_map::{DisplayRow, is_foldable},
    language::TAB_WIDTH,
    style::EditorStyle,
};

const SCROLLBAR_WIDTH: Pixels = px(10.);
const MIN_THUMB: Pixels = px(28.);
const HOVER_DELAY: Duration = Duration::from_millis(350);

/// Where everything was drawn last, for turning screen positions back into text.
pub(crate) struct PositionMap {
    pub bounds: Bounds<Pixels>,
    /// The top left of the first row, as if nothing were scrolled.
    origin: ScreenPoint<Pixels>,
    scroll: ScreenPoint<Pixels>,
    scroll_max: ScreenPoint<Pixels>,
    line_height: Pixels,
    rows: Rc<Vec<(usize, DisplayRow, RowLine)>>,
    row_count: usize,
}

/// A row as shaped for the screen. Tabs are drawn as spaces up to the next tab stop, so the
/// shaped text can be longer than the row; `columns` maps each byte of the row to where it
/// starts in the shaped text. Everything outside this type speaks in the row's own bytes.
pub(crate) struct RowLine {
    line: ShapedLine,
    columns: Option<Box<[usize]>>,
}

impl RowLine {
    fn plain(line: ShapedLine) -> Self {
        Self {
            line,
            columns: None,
        }
    }

    /// Shapes `text`, coloured by `runs` measured in its own bytes, with tabs expanded.
    fn shape(
        text: String,
        runs: &[TextRun],
        shape: impl Fn(String, &[TextRun]) -> ShapedLine,
    ) -> Self {
        if !text.contains('\t') {
            return Self::plain(shape(text, runs));
        }
        let mut shown = String::with_capacity(text.len() + 8);
        let mut columns = vec![0; text.len() + 1];
        let mut cells = 0;
        for (index, character) in text.char_indices() {
            columns[index..index + character.len_utf8()].fill(shown.len());
            if character == '\t' {
                let spaces = TAB_WIDTH - cells % TAB_WIDTH;
                shown.extend(std::iter::repeat_n(' ', spaces));
                cells += spaces;
            } else {
                shown.push(character);
                cells += 1;
            }
        }
        columns[text.len()] = shown.len();
        let mut at = 0;
        let runs: Vec<TextRun> = runs
            .iter()
            .map(|run| {
                let end = (at + run.len).min(text.len());
                let len = columns[end] - columns[at];
                at = end;
                TextRun { len, ..run.clone() }
            })
            .collect();
        Self {
            line: shape(shown, &runs),
            columns: Some(columns.into()),
        }
    }

    /// Bytes of the row, not of what was shaped.
    pub fn len(&self) -> usize {
        match &self.columns {
            Some(columns) => columns.len() - 1,
            None => self.line.len(),
        }
    }

    pub fn width(&self) -> Pixels {
        self.line.width()
    }

    pub fn x_for_index(&self, index: usize) -> Pixels {
        let shown = match &self.columns {
            Some(columns) => columns[index.min(columns.len() - 1)],
            None => index,
        };
        self.line.x_for_index(shown)
    }

    pub fn index_for_x(&self, x: Pixels) -> Option<usize> {
        self.line.index_for_x(x).map(|shown| self.row_index(shown))
    }

    pub fn closest_index_for_x(&self, x: Pixels) -> usize {
        let shown = self.line.closest_index_for_x(x);
        let index = self.row_index(shown);
        // Past the middle of a tab is closer to the character after it.
        match &self.columns {
            Some(columns) if index < self.len() && shown > columns[index] => {
                let start = self.line.x_for_index(columns[index]);
                let end = self.line.x_for_index(columns[index + 1]);
                if x - start > end - x {
                    index + 1
                } else {
                    index
                }
            }
            _ => index,
        }
    }

    /// The byte of the row that a byte of the shaped text belongs to.
    fn row_index(&self, shown: usize) -> usize {
        match &self.columns {
            Some(columns) => columns
                .partition_point(|start| *start <= shown)
                .saturating_sub(1),
            None => shown,
        }
    }

    fn paint(
        &self,
        origin: ScreenPoint<Pixels>,
        line_height: Pixels,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.line
            .paint(origin, line_height, TextAlign::Left, None, window, cx)
            .ok();
    }
}

impl PositionMap {
    pub fn visible_rows(&self) -> usize {
        (self.bounds.size.height / self.line_height) as usize
    }

    pub fn clamp_scroll(&self, scroll: ScreenPoint<Pixels>) -> ScreenPoint<Pixels> {
        point(
            scroll.x.clamp(px(0.), self.scroll_max.x),
            scroll.y.clamp(px(0.), self.scroll_max.y),
        )
    }

    pub fn offset_at(&self, editor: &Editor, position: ScreenPoint<Pixels>) -> usize {
        let y = position.y - self.origin.y + self.scroll.y;
        if y < px(0.) {
            return 0;
        }
        let index = (y / self.line_height) as usize;
        if index >= self.row_count {
            return editor.buffer.len();
        }
        let shown = self.rows.iter().find(|(row, ..)| *row == index);
        match shown {
            Some((_, row, line)) if row.buffer_row < editor.buffer.row_count() => {
                let x = position.x - self.origin.x + self.scroll.x;
                let column = line.closest_index_for_x(x).min(row.columns.len());
                let start = editor.buffer.row_start(row.buffer_row) + row.columns.start;
                editor.buffer.floor(start + column)
            }
            // Dragging past an edge: the nearest row's start is close enough.
            _ => {
                let row = editor.display_map.display_row(&editor.buffer, index);
                editor.buffer.row_start(row.buffer_row) + row.columns.start
            }
        }
    }

    /// The text directly under the pointer, if there is any.
    fn offset_over(&self, editor: &Editor, position: ScreenPoint<Pixels>) -> Option<usize> {
        let index = ((position.y - self.origin.y + self.scroll.y) / self.line_height).floor();
        let (_, row, line) = self.rows.iter().find(|(row, ..)| *row as f32 == index)?;
        let column = line.index_for_x(position.x - self.origin.x + self.scroll.x)?;
        (row.buffer_row < editor.buffer.row_count()).then(|| {
            let start = editor.buffer.row_start(row.buffer_row) + row.columns.start;
            editor.buffer.floor(start + column)
        })
    }

    pub fn caret_bounds(&self, editor: &Editor, offset: usize) -> Option<Bounds<Pixels>> {
        let target = editor.buffer.point(editor.buffer.floor(offset));
        let index = editor.display_map.row_for_point(target);
        let (_, row, line) = self.rows.iter().find(|(row, ..)| *row == index)?;
        let x = line.x_for_index(
            target
                .column
                .saturating_sub(row.columns.start)
                .min(line.len()),
        );
        Some(Bounds::new(
            self.row_origin(index) + point(x, px(0.)),
            size(px(2.), self.line_height),
        ))
    }

    fn row_origin(&self, index: usize) -> ScreenPoint<Pixels> {
        self.origin - self.scroll + point(px(0.), self.line_height * index as f32)
    }
}

pub(crate) struct EditorElement {
    editor: Entity<Editor>,
}

impl EditorElement {
    pub fn new(editor: Entity<Editor>) -> Self {
        Self { editor }
    }
}

pub(crate) struct Layout {
    hitbox: Hitbox,
    gutter: Pixels,
    rows: Rc<Vec<(usize, DisplayRow, RowLine)>>,
    line_numbers: Vec<(ScreenPoint<Pixels>, ShapedLine)>,
    chevrons: Vec<Chevron>,
    backgrounds: Vec<PaintQuad>,
    squiggles: Vec<(ScreenPoint<Pixels>, Pixels, Hsla)>,
    ellipses: Vec<(ScreenPoint<Pixels>, ShapedLine)>,
    caret: Option<PaintQuad>,
    thumb: Option<Bounds<Pixels>>,
    line_height: Pixels,
    text_bounds: Bounds<Pixels>,
}

/// A fold arrow in the gutter.
#[derive(Clone)]
struct Chevron {
    bounds: Bounds<Pixels>,
    /// Its own, so the pointer can change over it without the editor drawing again.
    hitbox: Hitbox,
    buffer_row: usize,
    folded: bool,
    color: Hsla,
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = Layout;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = match self.editor.read(cx).mode {
            Mode::SingleLine => window.line_height().into(),
            Mode::Full => relative(1.).into(),
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Layout {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        self.editor
            .update(cx, |editor, cx| layout(editor, bounds, hitbox, window, cx))
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        layout: &mut Layout,
        window: &mut Window,
        cx: &mut App,
    ) {
        let style = EditorStyle::get(cx);
        let focus_handle = self.editor.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.editor.clone()),
            cx,
        );
        window.set_cursor_style(CursorStyle::IBeam, &layout.hitbox);
        for chevron in &layout.chevrons {
            window.set_cursor_style(CursorStyle::PointingHand, &chevron.hitbox);
        }

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for (origin, number) in &layout.line_numbers {
                number
                    .paint(
                        *origin,
                        layout.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                    .ok();
            }
            for chevron in &layout.chevrons {
                paint_chevron(chevron.bounds, chevron.folded, chevron.color, window);
            }
        });
        let text_mask = ContentMask {
            bounds: layout.text_bounds,
        };
        window.with_content_mask(Some(text_mask), |window| {
            for quad in layout.backgrounds.drain(..) {
                window.paint_quad(quad);
            }
            let positions = |index: usize, cx: &App| {
                self.editor
                    .read(cx)
                    .positions
                    .as_ref()
                    .map(|map| map.row_origin(index))
            };
            for (index, _, line) in layout.rows.iter() {
                if let Some(origin) = positions(*index, cx) {
                    line.paint(origin, layout.line_height, window, cx);
                }
            }
            for (origin, line) in &layout.ellipses {
                line.paint(
                    *origin,
                    layout.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                )
                .ok();
            }
            for (origin, width, color) in layout.squiggles.drain(..) {
                let style = UnderlineStyle {
                    thickness: px(1.),
                    color: Some(color),
                    wavy: true,
                };
                window.paint_underline(origin, width, &style);
            }
            if focus_handle.is_focused(window)
                && let Some(caret) = layout.caret.take()
            {
                window.paint_quad(caret);
            }
        });
        if let Some(thumb) = layout.thumb {
            let dragging = self.editor.read(cx).scroll_drag.is_some();
            let mut quad = fill(thumb, style.muted.opacity(if dragging { 0.6 } else { 0.3 }));
            quad.corner_radii = Corners::all(px(4.));
            window.paint_quad(quad);
        }
        self.register_mouse(bounds, layout, window);
    }
}

fn layout(
    editor: &mut Editor,
    bounds: Bounds<Pixels>,
    hitbox: Hitbox,
    window: &mut Window,
    cx: &mut App,
) -> Layout {
    let style = EditorStyle::get(cx);
    let full = editor.mode == Mode::Full;
    let text_style = window.text_style();
    let (font, font_size, line_height, color) = if full {
        (
            style.font.clone(),
            style.font_size,
            style.line_height,
            style.text,
        )
    } else {
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        (
            text_style.font(),
            font_size,
            window.line_height(),
            text_style.color,
        )
    };
    let text_system = window.text_system().clone();
    let run = |len: usize, color: Hsla| TextRun {
        len,
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let shape = |text: String, runs: &[TextRun]| {
        text_system.shape_line(SharedString::from(text), font_size, runs, None)
    };

    let cell = text_system
        .ch_advance(text_system.resolve_font(&font), font_size)
        .unwrap_or(font_size * 0.6);
    let digits = editor.buffer.row_count().to_string().len().max(3);
    let gutter = if full {
        cell * digits as f32 + px(38.)
    } else {
        px(0.)
    };
    let right = if full { SCROLLBAR_WIDTH } else { px(2.) };
    let text_bounds = Bounds::from_corners(
        point(bounds.left() + gutter, bounds.top()),
        point(bounds.right() - right, bounds.bottom()),
    );
    let columns = (editor.soft_wrap && full && text_bounds.size.width > cell * 10.)
        .then(|| (text_bounds.size.width / cell) as usize);
    if editor.display_map.set_wrap_columns(&editor.buffer, columns) {
        editor.reveal_caret = true;
    }

    let padding = if full { px(6.) } else { px(0.) };
    let origin = point(text_bounds.left(), bounds.top() + padding);
    let row_count = editor.display_map.row_count();
    let content_height = line_height * row_count as f32 + padding * 2.;
    // Let the last line scroll up to the middle, so there is room to write below it.
    let overscroll = if full && content_height > bounds.size.height {
        bounds.size.height / 2.
    } else {
        px(0.)
    };
    let max_y = (content_height + overscroll - bounds.size.height).max(px(0.));

    let caret = editor.buffer.point(editor.selection.head);
    let caret_row = editor.display_map.row_for_point(caret);
    if editor.reveal_caret && full {
        let top = line_height * caret_row as f32;
        let bottom = top + line_height + padding * 2.;
        // A jump lands in the middle; a step scrolls just enough.
        let distance = if top < editor.scroll.y {
            editor.scroll.y - top
        } else {
            bottom - editor.scroll.y - bounds.size.height
        };
        if distance > bounds.size.height / 2. {
            editor.scroll.y = top - bounds.size.height / 2.;
        } else if top < editor.scroll.y {
            editor.scroll.y = top;
        } else if distance > px(0.) {
            editor.scroll.y = bottom - bounds.size.height;
        }
    }
    editor.scroll.y = editor.scroll.y.clamp(px(0.), max_y);

    let first = ((editor.scroll.y - padding).max(px(0.)) / line_height) as usize;
    let last = row_count.min(first + (bounds.size.height / line_height) as usize + 2);
    let display_rows: Vec<_> = (first..last)
        .map(|index| (index, editor.display_map.display_row(&editor.buffer, index)))
        .collect();

    let placeholder = editor.buffer.is_empty() && !editor.placeholder.is_empty();
    let mut rows = Vec::with_capacity(display_rows.len());
    for (index, row) in display_rows {
        let start = editor.buffer.row_start(row.buffer_row);
        let range = start + row.columns.start..start + row.columns.end;
        let line = if placeholder {
            RowLine::plain(shape(
                editor.placeholder.to_string(),
                &[run(editor.placeholder.len(), style.muted)],
            ))
        } else {
            let text = editor.buffer.slice(range.clone()).to_string();
            let mut runs = Vec::new();
            let mut at = range.start;
            if full {
                for (span, highlight) in editor
                    .syntax
                    .highlights(editor.buffer.text(), range.clone())
                {
                    // An interpolated tree can be briefly out of step with character boundaries.
                    let span = editor.buffer.floor(span.start)..editor.buffer.floor(span.end);
                    if span.start < at || span.is_empty() {
                        continue;
                    }
                    if span.start > at {
                        runs.push(run(span.start - at, color));
                    }
                    runs.push(run(span.len(), style.syntax.get(highlight)));
                    at = span.end;
                }
            }
            if at < range.end {
                runs.push(run(range.end - at, color));
            }
            if let Some(marked) = &editor.marked {
                underline(&mut runs, &range, marked, color);
            }
            RowLine::shape(text, &runs, shape)
        };
        rows.push((index, row, line));
    }
    let rows = Rc::new(rows);

    let widest = rows
        .iter()
        .map(|(_, _, line)| line.width())
        .fold(px(0.), Pixels::max);
    let max_x = if columns.is_some() || placeholder {
        px(0.)
    } else {
        (widest + px(4.) - text_bounds.size.width).max(px(0.))
    };
    if editor.reveal_caret
        && columns.is_none()
        && let Some((_, row, line)) = rows.iter().find(|(index, ..)| *index == caret_row)
    {
        let x = line.x_for_index(caret.column.saturating_sub(row.columns.start));
        if x < editor.scroll.x {
            editor.scroll.x = x;
        } else if x + px(4.) > editor.scroll.x + text_bounds.size.width {
            editor.scroll.x = x + px(4.) - text_bounds.size.width;
        }
    }
    editor.scroll.x = editor.scroll.x.clamp(px(0.), max_x);
    editor.reveal_caret = false;

    let positions = PositionMap {
        bounds,
        origin,
        scroll: editor.scroll,
        scroll_max: point(max_x, max_y),
        line_height,
        rows: rows.clone(),
        row_count,
    };

    let mut backgrounds = Vec::new();
    let mut line_numbers = Vec::new();
    let mut chevrons = Vec::new();
    let mut ellipses = Vec::new();
    // Hitboxes made in this prepaint can't be hovered yet, so the mouse handler keeps track.
    let hovering_gutter = editor.hovering_gutter;
    for (index, row, line) in rows.iter() {
        let row_origin = positions.row_origin(*index);
        if full && *index == caret_row && editor.selection.is_empty() {
            let left = point(text_bounds.left(), row_origin.y);
            let width = size(text_bounds.size.width, line_height);
            backgrounds.push(fill(Bounds::new(left, width), style.active_line));
        }
        if !full || !row.first {
            continue;
        }
        let number = (row.buffer_row + 1).to_string();
        let tone = if row.buffer_row == caret.row {
            style.text
        } else {
            style.muted.opacity(0.7)
        };
        let number = shape(number.clone(), &[run(number.len(), tone)]);
        let x = text_bounds.left() - px(24.) - number.width();
        line_numbers.push((point(x, row_origin.y), number));
        let folded = editor.display_map.is_folded(row.buffer_row);
        if folded || is_foldable(&editor.buffer, row.buffer_row, editor.language) {
            let origin = point(text_bounds.left() - px(20.), row_origin.y);
            let area = Bounds::new(origin, size(px(16.), line_height));
            // Faint until the pointer is near, so they show where folds are without crowding.
            let color = if folded || hovering_gutter {
                style.muted
            } else {
                style.muted.opacity(0.35)
            };
            chevrons.push(Chevron {
                bounds: area,
                // Rows scrolled partly out of view mustn't catch the pointer outside the editor.
                hitbox: window.insert_hitbox(area.intersect(&bounds), HitboxBehavior::Normal),
                buffer_row: row.buffer_row,
                folded,
                color,
            });
        }
        if folded && row.last {
            let text = " ⋯".to_string();
            let mark = shape(text.clone(), &[run(text.len(), style.muted)]);
            ellipses.push((row_origin + point(line.width(), px(0.)), mark));
        }
    }
    if full {
        paint_guides(editor, &rows, &positions, cell, &style, &mut backgrounds);
    }

    // Matches and diagnostics can cover the whole document, so only those on screen are laid out.
    let visible = rows.first().zip(rows.last()).map_or(0..0, |(first, last)| {
        let start = editor.buffer.row_start(first.1.buffer_row) + first.1.columns.start;
        start..editor.buffer.row_start(last.1.buffer_row) + last.1.columns.end
    });
    let on_screen = |range: &Range<usize>| range.end > visible.start && range.start <= visible.end;
    let mut highlight = |range: &Range<usize>, color: Hsla, newline: bool| {
        for area in range_bounds(editor, &rows, &positions, range, cell, newline) {
            let mut quad = fill(area, color);
            quad.corner_radii = Corners::all(px(2.));
            backgrounds.push(quad);
        }
    };
    if let Some(find) = &editor.find {
        // In order and never overlapping, so their ends are in order too.
        let first = find
            .matches
            .partition_point(|found| found.end <= visible.start);
        for found in find.matches[first..]
            .iter()
            .take_while(|found| found.start <= visible.end)
        {
            highlight(found, style.find_match, false);
        }
    }
    if !editor.selection.is_empty() {
        highlight(&editor.selection.range(), style.selection, true);
    }
    let mut squiggles = Vec::new();
    for diagnostic in editor.diagnostics.iter().rev() {
        let color = match diagnostic.severity {
            Severity::Error => style.error,
            Severity::Warning => style.warning,
        };
        // An empty range still needs something to point at.
        let end = diagnostic
            .range
            .end
            .max(editor.buffer.next_grapheme(diagnostic.range.start));
        let range = diagnostic.range.start..end;
        if !on_screen(&range) {
            continue;
        }
        for area in range_bounds(editor, &rows, &positions, &range, cell, false) {
            let origin = point(area.left(), area.bottom() - px(3.));
            squiggles.push((origin, area.size.width, color));
        }
    }

    let caret = (editor.caret_visible && editor.focus_handle.is_focused(window))
        .then(|| positions.caret_bounds(editor, editor.selection.head))
        .flatten()
        .map(|area| {
            let inset = (line_height - font_size * 1.35).max(px(0.)) / 2.;
            let origin = area.origin + point(px(0.), inset);
            fill(
                Bounds::new(origin, size(px(2.), line_height - inset * 2.)),
                style.caret,
            )
        });

    let thumb = (full && max_y > px(0.)).then(|| {
        let track = bounds.size.height;
        let height = (track * (track / (max_y + track))).max(MIN_THUMB);
        let y = (track - height) * (editor.scroll.y / max_y);
        Bounds::new(
            point(bounds.right() - SCROLLBAR_WIDTH + px(1.), bounds.top() + y),
            size(SCROLLBAR_WIDTH - px(3.), height),
        )
    });
    editor.positions = Some(positions);

    Layout {
        hitbox,
        gutter,
        rows,
        line_numbers,
        chevrons,
        backgrounds,
        squiggles,
        ellipses,
        caret,
        thumb,
        line_height,
        text_bounds,
    }
}

/// Underlines text that an input method is still composing.
fn underline(runs: &mut Vec<TextRun>, row: &Range<usize>, marked: &Range<usize>, color: Hsla) {
    let mut at = row.start;
    let mut result = Vec::with_capacity(runs.len() + 2);
    for run in runs.drain(..) {
        let end = at + run.len;
        let cuts = [
            at,
            marked.start.clamp(at, end),
            marked.end.clamp(at, end),
            end,
        ];
        for (part, pair) in cuts.windows(2).enumerate() {
            if pair[1] > pair[0] {
                let mut piece = run.clone();
                piece.len = pair[1] - pair[0];
                if part == 1 {
                    piece.underline = Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(color),
                        wavy: false,
                    });
                }
                result.push(piece);
            }
        }
        at = end;
    }
    *runs = result;
}

/// The rectangles covering `range` on the visible rows.
fn range_bounds(
    editor: &Editor,
    rows: &[(usize, DisplayRow, RowLine)],
    positions: &PositionMap,
    range: &Range<usize>,
    cell: Pixels,
    newline: bool,
) -> Vec<Bounds<Pixels>> {
    rows.iter()
        .filter_map(|(index, row, line)| {
            let line_start = editor.buffer.row_start(row.buffer_row);
            let (start, end) = (line_start + row.columns.start, line_start + row.columns.end);
            if range.start > end || range.end < start || range.end == start {
                return None;
            }
            let left = line.x_for_index(range.start.max(start) - start);
            let mut right = line.x_for_index(range.end.min(end) - start);
            // Show that the line break itself is selected.
            if newline && range.end > end && row.last {
                right += cell / 2.;
            }
            (right > left).then(|| {
                let origin = positions.row_origin(*index);
                Bounds::new(
                    origin + point(left, px(0.)),
                    size(right - left, positions.line_height),
                )
            })
        })
        .collect()
}

fn paint_guides(
    editor: &Editor,
    rows: &[(usize, DisplayRow, RowLine)],
    positions: &PositionMap,
    cell: Pixels,
    style: &EditorStyle,
    quads: &mut Vec<PaintQuad>,
) {
    let step = match editor.indent_unit() {
        unit if unit == "\t" => TAB_WIDTH,
        unit => unit.len(),
    };
    let mut previous = 0;
    for (index, row, _) in rows {
        let line = editor.buffer.row_text(row.buffer_row);
        let trimmed = line.trim_start_matches([' ', '\t']);
        // Blank lines continue the guides above them.
        let indent = if trimmed.is_empty() {
            previous
        } else {
            line[..line.len() - trimmed.len()]
                .chars()
                .fold(0, |cells, character| match character {
                    '\t' => (cells / TAB_WIDTH + 1) * TAB_WIDTH,
                    _ => cells + 1,
                })
        };
        previous = indent;
        for column in (step..indent.min(60)).step_by(step) {
            let origin = positions.row_origin(*index) + point(cell * column as f32, px(0.));
            quads.push(fill(
                Bounds::new(origin, size(px(1.), positions.line_height)),
                style.guide,
            ));
        }
    }
}

fn paint_chevron(bounds: Bounds<Pixels>, folded: bool, color: Hsla, window: &mut Window) {
    let center = bounds.center();
    let (long, short) = (px(3.5), px(2.));
    let points = if folded {
        [(-short, -long), (short, px(0.)), (-short, long)]
    } else {
        [(-long, -short), (px(0.), short), (long, -short)]
    };
    let mut path = gpui::PathBuilder::stroke(px(1.3));
    path.move_to(center + point(points[0].0, points[0].1));
    path.line_to(center + point(points[1].0, points[1].1));
    path.line_to(center + point(points[2].0, points[2].1));
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

impl EditorElement {
    fn register_mouse(&self, bounds: Bounds<Pixels>, layout: &Layout, window: &mut Window) {
        let line_height = layout.line_height;

        window.on_mouse_event({
            let (editor, hitbox) = (self.editor.clone(), layout.hitbox.clone());
            move |event: &ScrollEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                    editor.update(cx, |editor, cx| {
                        if editor.mode == Mode::Full {
                            let mut delta = event.delta.pixel_delta(line_height);
                            if event.delta.precise() {
                                editor.scroll_gesture.filter(&mut delta, event.touch_phase);
                            }
                            editor.scroll_by(delta, cx);
                            cx.stop_propagation();
                        }
                    });
                }
            }
        });

        window.on_mouse_event({
            let (editor, hitbox) = (self.editor.clone(), layout.hitbox.clone());
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Right
                    && hitbox.is_hovered(window)
                {
                    editor.update(cx, |editor, cx| {
                        editor.open_context_menu(event.position, window, cx)
                    });
                    // Not also the menu of whatever row or panel the editor sits in.
                    cx.stop_propagation();
                }
            }
        });

        window.on_mouse_event({
            let (editor, hitbox) = (self.editor.clone(), layout.hitbox.clone());
            let (thumb, chevrons, gutter) = (layout.thumb, layout.chevrons.clone(), layout.gutter);
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || event.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                editor.update(cx, |editor, cx| {
                    window.focus(&editor.focus_handle, cx);
                    let position = event.position;
                    if let Some(thumb) = thumb
                        && position.x >= bounds.right() - SCROLLBAR_WIDTH
                    {
                        let grab = if thumb.contains(&position) {
                            position.y - thumb.top()
                        } else {
                            thumb.size.height / 2.
                        };
                        editor.scroll_drag = Some(grab);
                        editor.drag_scrollbar(position.y, thumb.size.height, cx);
                    } else if let Some(chevron) = chevrons
                        .iter()
                        .find(|chevron| chevron.bounds.contains(&position))
                    {
                        editor.toggle_fold(chevron.buffer_row, cx);
                    } else {
                        let whole_line = gutter > px(0.) && position.x < bounds.left() + gutter;
                        editor.mouse_down(event, whole_line, cx);
                    }
                });
                cx.stop_propagation();
            }
        });

        window.on_mouse_event({
            let (editor, hitbox, thumb) =
                (self.editor.clone(), layout.hitbox.clone(), layout.thumb);
            let gutter = layout.gutter;
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let hovered = hitbox.is_hovered(window);
                editor.update(cx, |editor, cx| {
                    if event.pressed_button == Some(MouseButton::Left) {
                        if editor.scroll_drag.is_some() {
                            let height = thumb.map_or(MIN_THUMB, |thumb| thumb.size.height);
                            editor.drag_scrollbar(event.position.y, height, cx);
                        } else if editor.drag.is_some() {
                            editor.mouse_dragged(event.position, cx);
                        }
                        return;
                    }
                    let in_gutter =
                        gutter > px(0.) && hovered && event.position.x < bounds.left() + gutter;
                    if in_gutter != editor.hovering_gutter {
                        // Fold arrows brighten while the pointer is in the gutter.
                        editor.hovering_gutter = in_gutter;
                        cx.notify();
                    }
                    if editor.mode == Mode::Full {
                        editor.mouse_hovered(hovered.then_some(event.position), cx);
                    }
                });
            }
        });

        window.on_mouse_event({
            let editor = self.editor.clone();
            move |event: &MouseUpEvent, _, _, cx| {
                if event.button == MouseButton::Left {
                    editor.update(cx, |editor, cx| {
                        if editor.drag.take().is_some() | editor.scroll_drag.take().is_some() {
                            cx.notify();
                        }
                    });
                }
            }
        });
    }
}

impl Editor {
    fn mouse_down(
        &mut self,
        event: &MouseDownEvent,
        whole_line: bool,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(positions) = &self.positions else {
            return;
        };
        let offset = positions.offset_at(self, event.position);
        self.hover = None;
        let line = |this: &Self| {
            let row = this.buffer.point(offset).row;
            let start = this.buffer.row_start(row);
            let end = if row + 1 < this.buffer.row_count() {
                this.buffer.row_start(row + 1)
            } else {
                this.buffer.len()
            };
            (start, end)
        };
        let (drag, selection) = if whole_line || event.click_count >= 3 {
            let (start, end) = line(self);
            (
                DragGranularity::Line { start, end },
                Selection {
                    tail: start,
                    head: end,
                },
            )
        } else if event.click_count == 2 {
            let word = self.buffer.word_range(offset);
            let selection = Selection {
                tail: word.start,
                head: word.end,
            };
            (
                DragGranularity::Word {
                    start: word.start,
                    end: word.end,
                },
                selection,
            )
        } else {
            let tail = if event.modifiers.shift {
                self.selection.tail
            } else {
                offset
            };
            (DragGranularity::Character, Selection { tail, head: offset })
        };
        self.drag = Some(drag);
        self.select(selection, cx);
    }

    fn mouse_dragged(&mut self, position: ScreenPoint<Pixels>, cx: &mut gpui::Context<Self>) {
        let (Some(positions), Some(drag)) = (&self.positions, self.drag) else {
            return;
        };
        let offset = positions.offset_at(self, position);
        let extend = |start: usize, end: usize, unit: Range<usize>| {
            if offset < start {
                Selection {
                    tail: end,
                    head: unit.start,
                }
            } else {
                Selection {
                    tail: start,
                    head: unit.end.max(end),
                }
            }
        };
        let selection = match drag {
            DragGranularity::Character => Selection {
                tail: self.selection.tail,
                head: offset,
            },
            DragGranularity::Word { start, end } => {
                extend(start, end, self.buffer.word_range(offset))
            }
            DragGranularity::Line { start, end } => {
                let row = self.buffer.point(offset).row;
                let next = if row + 1 < self.buffer.row_count() {
                    self.buffer.row_start(row + 1)
                } else {
                    self.buffer.len()
                };
                extend(start, end, self.buffer.row_start(row)..next)
            }
        };
        if selection != self.selection {
            self.select(selection, cx);
        }
    }

    fn mouse_hovered(
        &mut self,
        position: Option<ScreenPoint<Pixels>>,
        cx: &mut gpui::Context<Self>,
    ) {
        let offset = position
            .zip(self.positions.as_ref())
            .and_then(|(position, positions)| positions.offset_over(self, position));
        if let (Some(hover), Some(offset)) = (&self.hover, offset)
            && hover.range.contains(&offset)
        {
            return;
        }
        if self.hover.take().is_some() {
            cx.notify();
        }
        self.hover_task = offset.map(|offset| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(HOVER_DELAY).await;
                this.update(cx, |this, cx| {
                    if this.completions.is_none() && offset <= this.buffer.len() {
                        this.hover = this.hover_at(offset, cx);
                        cx.notify();
                    }
                })
                .ok();
            })
        });
    }

    fn drag_scrollbar(&mut self, y: Pixels, thumb: Pixels, cx: &mut gpui::Context<Self>) {
        let (Some(positions), Some(grab)) = (&self.positions, self.scroll_drag) else {
            return;
        };
        let travel = (positions.bounds.size.height - thumb).max(px(1.));
        let fraction = ((y - grab - positions.bounds.top()) / travel).clamp(0., 1.);
        self.scroll.y = positions.scroll_max.y * fraction;
        cx.notify();
    }
}
