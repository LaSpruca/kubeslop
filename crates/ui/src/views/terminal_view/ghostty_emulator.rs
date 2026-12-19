//! The terminal core built on Ghostty's `libghostty-vt`: rewraps lines on resize and answers
//! terminal queries itself. Its types may not leave the thread that made them, which suits a
//! view that only lives on the main thread.

use gpui::{Hsla, Rgba, rgb};
use libghostty_vt::{
    Terminal,
    color::{Palette, PaletteIndex, Rgb},
    effect::{
        ConformanceLevel, DeviceAttributeFeature, DeviceAttributes, DeviceType, OnDeviceAttributes,
        OnPtyWrite, OnSize, OnXtversion, PrimaryDeviceAttributes, SecondaryDeviceAttributes,
        TertiaryDeviceAttributes,
    },
    error::Result,
    fmt::Formatter,
    mode::Mode,
    point::{Coordinate, Point},
    render::{CellIterator, RenderState, RowIterator},
    report::SizeReportSize,
    screen::CellWide,
    selection::Selection,
    style::Underline,
    terminal::ScrollViewport,
};

use super::Cell;
use crate::{ansi, theme};

/// Answers what programs ask. Ghostty works the answers out; this keeps them until the view sends
/// them, and fills in what only the app knows.
struct Answers {
    pending: Vec<u8>,
    /// Width and height of a cell in pixels.
    cell_size: (u32, u32),
}

impl OnPtyWrite for Answers {
    fn on_pty_write<'t>(&mut self, _: &'t Terminal<'_>, data: &'t [u8]) {
        self.pending.extend_from_slice(data);
    }
}

impl OnXtversion for Answers {
    fn on_xtversion<'t>(&mut self, _: &'t Terminal<'_>) -> Option<&'t [u8]> {
        Some(concat!("kubeslop ", env!("CARGO_PKG_VERSION")).as_bytes())
    }
}

impl OnDeviceAttributes for Answers {
    fn on_device_attributes(&mut self, _: &Terminal<'_>) -> Option<DeviceAttributes> {
        Some(DeviceAttributes {
            primary: PrimaryDeviceAttributes::new(
                ConformanceLevel::VT220,
                &[DeviceAttributeFeature::ANSI_COLOR],
            ),
            secondary: SecondaryDeviceAttributes {
                device_type: DeviceType::VT220,
                firmware_version: 10,
                rom_cartridge: 0,
            },
            tertiary: TertiaryDeviceAttributes::default(),
        })
    }
}

impl OnSize for Answers {
    fn on_size(&mut self, terminal: &Terminal<'_>) -> Option<SizeReportSize> {
        let (cell_width, cell_height) = self.cell_size;
        Some(SizeReportSize {
            rows: terminal.rows().ok()?,
            columns: terminal.cols().ok()?,
            cell_width,
            cell_height,
        })
    }
}

pub struct Emulator {
    terminal: Terminal<'static>,
    render: RenderState<'static>,
    rows: RowIterator<'static>,
    cells: CellIterator<'static>,
    /// Reused for each cell's text, so drawing allocates once.
    text: String,
}

impl Emulator {
    pub fn new(rows: u16, columns: u16, scrollback: usize) -> Self {
        match Self::try_new(rows, columns, scrollback) {
            Ok(emulator) => emulator,
            // Only running out of memory fails here, and the app cannot go on without it anyway.
            Err(error) => panic!("could not make a terminal: {error}"),
        }
    }

    fn try_new(rows: u16, columns: u16, scrollback: usize) -> Result<Self> {
        let mut terminal = Terminal::new(columns, rows)?;
        terminal
            // `None` would mean the default limit, which is far below what the line limit asks for.
            .set_scrollback_max_bytes(Some(usize::MAX))?
            .set_scrollback_max_lines(Some(scrollback))?;
        color(&mut terminal)?;
        terminal
            .register_effects(Answers {
                pending: Vec::new(),
                cell_size: (8, 18),
            })?
            .with_on_pty_write()?
            .with_on_xtversion()?
            .with_on_device_attributes()?
            .with_on_size()?;
        Ok(Self {
            terminal,
            render: RenderState::new()?,
            rows: RowIterator::new()?,
            cells: CellIterator::new()?,
            text: String::new(),
        })
    }

    /// Takes the theme's colours, for what is on screen and what comes.
    pub fn recolor(&mut self) {
        if let Err(error) = color(&mut self.terminal) {
            log::warn!("the terminal could not take the theme's colours: {error}");
        }
    }

    /// Takes the program's output, and gives back what the terminal answers it.
    pub fn process(&mut self, data: &[u8]) -> Vec<u8> {
        self.terminal.vt_write(data);
        self.terminal
            .effect_handler_mut::<Answers>()
            .map(|answers| std::mem::take(&mut answers.pending))
            .unwrap_or_default()
    }

    /// Rows, then columns.
    pub fn size(&self) -> (u16, u16) {
        (
            self.terminal.rows().unwrap_or(1),
            self.terminal.cols().unwrap_or(1),
        )
    }

    pub fn resize(&mut self, rows: u16, columns: u16, cell_width: u32, cell_height: u32) {
        if let Ok(answers) = self.terminal.effect_handler_mut::<Answers>() {
            answers.cell_size = (cell_width, cell_height);
        }
        if let Err(error) = self.terminal.resize(columns, rows, cell_width, cell_height) {
            log::warn!("the terminal could not be resized: {error}");
        }
    }

    /// Where the cursor is, when the program has not hidden it.
    pub fn cursor(&self) -> Option<(u16, u16)> {
        self.terminal
            .is_cursor_visible()
            .unwrap_or(true)
            .then(|| self.cursor_position())
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        (
            self.terminal.cursor_y().unwrap_or(0),
            self.terminal.cursor_x().unwrap_or(0),
        )
    }

    pub fn application_cursor(&self) -> bool {
        self.terminal.mode(Mode::DECCKM).unwrap_or(false)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.terminal.mode(Mode::BRACKETED_PASTE).unwrap_or(false)
    }

    /// Shows the screen as it was this many lines ago, as far as the scrollback goes, and says
    /// how far that was.
    pub fn scroll_back(&mut self, lines: usize) -> usize {
        let scrolled = self
            .terminal
            .scroll_viewport(ScrollViewport::Bottom)
            .and_then(|()| match lines {
                0 => Ok(()),
                _ => self
                    .terminal
                    .scroll_viewport(ScrollViewport::Delta(-(lines as isize))),
            });
        if let Err(error) = scrolled {
            log::warn!("the terminal could not scroll: {error}");
        }
        self.terminal.scrollbar().map_or(0, |bar| {
            bar.total.saturating_sub(bar.offset + bar.len) as usize
        })
    }

    /// The text between two cells on screen, the end cell left out.
    pub fn text_between(&self, start: (u16, u16), end: (u16, u16)) -> String {
        let (_, columns) = self.size();
        // Ghostty's selections include their last cell.
        let last = match end {
            _ if start >= end => return String::new(),
            (row, 0) => (row - 1, columns - 1),
            (row, column) => (row, column - 1),
        };
        let at = |(row, column): (u16, u16)| {
            self.terminal.grid_ref(Point::Viewport(Coordinate {
                x: column,
                y: u32::from(row),
            }))
        };
        let (Ok(from), Ok(to)) = (at(start), at(last)) else {
            return String::new();
        };
        let selection = Selection::new(&self.terminal, from, to, false);
        let text = Formatter::new(&self.terminal).and_then(|mut formatter| {
            formatter
                .set_unwrap(true)?
                .set_trim(true)?
                .set_selection(Some(selection))?;
            formatter
                .format_alloc(None)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        });
        text.unwrap_or_else(|error| {
            log::warn!("the selection could not be copied: {error}");
            String::new()
        })
    }

    /// Each cell on screen, row by row, leaving out the second half of wide characters.
    pub fn for_each_cell(&mut self, mut each: impl FnMut(u16, u16, &Cell<'_>)) {
        if let Err(error) = self.try_for_each_cell(&mut each) {
            log::warn!("the terminal could not be drawn: {error}");
        }
    }

    fn try_for_each_cell(&mut self, each: &mut impl FnMut(u16, u16, &Cell<'_>)) -> Result<()> {
        let Self {
            terminal,
            render,
            rows,
            cells,
            text,
            ..
        } = self;
        let snapshot = render.update(terminal)?;
        let mut rows = rows.update(&snapshot)?;
        let mut row = 0;
        while let Some(line) = rows.next() {
            let mut cells = cells.update(line)?;
            let mut column = 0;
            while let Some(cell) = cells.next() {
                let at = column;
                column += 1;
                if matches!(
                    cell.raw_cell()?.wide()?,
                    CellWide::SpacerTail | CellWide::SpacerHead
                ) {
                    continue;
                }
                text.clear();
                cell.graphemes_utf8(text)?;
                let style = cell.style()?;
                each(
                    row,
                    at,
                    &Cell {
                        text: if text.is_empty() { " " } else { text },
                        color: cell.fg_color()?.map(hsla),
                        background: cell.bg_color()?.map(hsla),
                        bold: style.bold,
                        italic: style.italic,
                        faint: style.faint,
                        inverse: style.inverse,
                        underline: style.underline != Underline::None,
                        strikethrough: style.strikethrough,
                    },
                );
            }
            row += 1;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn contents(&self) -> String {
        let (rows, columns) = self.size();
        self.text_between((0, 0), (rows - 1, columns))
    }
}

fn from_hex(value: u32) -> Rgb {
    Rgb {
        r: (value >> 16) as u8,
        g: (value >> 8) as u8,
        b: value as u8,
    }
}

fn color(terminal: &mut Terminal<'_>) -> Result<()> {
    let mut palette: Palette = terminal.default_color_palette()?;
    for index in 0..=255 {
        palette.set(PaletteIndex(index), from_hex(ansi::palette(index)));
    }
    terminal
        .set_default_color_palette(Some(palette))?
        .set_default_fg_color(Some(from_hsla(theme::text())))?
        .set_default_bg_color(Some(from_hsla(theme::background())))?
        .set_default_cursor_color(Some(from_hsla(theme::text())))?;
    Ok(())
}

fn from_hsla(color: Hsla) -> Rgb {
    let Rgba { r, g, b, .. } = color.to_rgb();
    let channel = |value: f32| (value.clamp(0., 1.) * 255.).round() as u8;
    Rgb {
        r: channel(r),
        g: channel(g),
        b: channel(b),
    }
}

fn hsla(color: Rgb) -> Hsla {
    Hsla::from(rgb(u32::from(color.r) << 16
        | u32::from(color.g) << 8
        | u32::from(color.b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(emulator: &mut Emulator, bytes: &str) -> String {
        String::from_utf8(emulator.process(bytes.as_bytes())).unwrap()
    }

    #[test]
    fn answers_what_programs_ask() {
        let mut emulator = Emulator::new(24, 80, 100);
        emulator.process(b"\x1b[5;10H");
        assert_eq!(answer(&mut emulator, "\x1b[6n"), "\x1b[5;10R");
        assert_eq!(answer(&mut emulator, "\x1b[c"), "\x1b[?62;22c");
        assert!(answer(&mut emulator, "\x1b[>q").contains("kubeslop"));
        assert_eq!(answer(&mut emulator, "\x1b[?2004$p"), "\x1b[?2004;2$y");
        assert!(
            answer(&mut emulator, "\x1b]11;?\x1b\\").contains("1515/1717/1c1c"),
            "the background is the theme's"
        );
    }

    #[test]
    fn rewraps_lines_when_it_narrows_and_widens() {
        let mut emulator = Emulator::new(5, 20, 100);
        emulator.process(b"0123456789abcdef\r\n");
        emulator.resize(5, 10, 8, 18);
        emulator.resize(5, 20, 8, 18);
        assert!(
            emulator.contents().starts_with("0123456789abcdef"),
            "{:?}",
            emulator.contents()
        );
    }

    #[test]
    fn draws_colours_and_wide_characters() {
        let mut emulator = Emulator::new(3, 10, 0);
        emulator.process("\x1b[31mred\x1b[0m 漢字".as_bytes());
        let mut cells = Vec::new();
        emulator.for_each_cell(|row, column, cell| {
            if row == 0 {
                cells.push((column, cell.text.to_string(), cell.color));
            }
        });
        assert_eq!(cells[0].1, "r");
        assert_eq!(cells[0].2, Some(hsla(from_hex(ansi::palette(1)))));
        assert_eq!(cells[3].2, None, "the default colour is left to the theme");
        let texts: Vec<_> = cells.iter().map(|cell| cell.1.as_str()).collect();
        assert_eq!(&texts[4..6], ["漢", "字"]);
        assert_eq!(cells[5].0, 6, "the wide character's second half is skipped");
    }

    #[test]
    fn keeps_about_as_many_lines_as_asked() {
        let mut emulator = Emulator::new(50, 200, 2000);
        for line in 0..5000 {
            emulator.process(format!("\x1b[32mINFO\x1b[0m {line}\r\n").as_bytes());
        }
        let kept = emulator.scroll_back(usize::MAX >> 1);
        // Old lines go a page at a time, so the limit is only roughly kept.
        assert!((1700..2500).contains(&kept), "{kept}");
    }

    #[test]
    fn scrolls_back_as_far_as_it_has() {
        let mut emulator = Emulator::new(3, 10, 100);
        for line in 0..10 {
            emulator.process(format!("{line}\r\n").as_bytes());
        }
        assert_eq!(emulator.scroll_back(2), 2);
        assert_eq!(emulator.scroll_back(1000), 8);
        assert_eq!(emulator.scroll_back(0), 0);
    }
}
