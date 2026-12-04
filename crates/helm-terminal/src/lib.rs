//! libghostty-vt as the emulator behind nsh's `Terminal` view.
//!
//! Only the emulator is replaced: the view, keys and events stay nsh's.
//! Modelled on `nsh-ghostty`'s `GhosttyEmulator`, without its GPU
//! renderer, themes or chrome, which Helm does not use.

use ghostty_vt::screen::{CellContentTag, CellWide};
use ghostty_vt::style::{StyleColor, Underline};
use ghostty_vt::terminal::{Mode, Point, PointCoordinate};
use ghostty_vt::{Event, Terminal, TerminalOptions};
use nsh_base::{
    TerminalColor, TerminalCursor, TerminalEmulator, TerminalEmulatorEvent,
    TerminalEmulatorFactory, TerminalLine, TerminalModes, TerminalRun,
    TerminalSize, TerminalStyle, VtEmulator,
};

/// Scrollback bytes libghostty may use per requested line; the line cap
/// set with `set_scrollback_max_lines` is what actually limits history.
const SCROLLBACK_BYTES_PER_LINE: usize = 1024;
/// Least scrollback byte budget when any scrollback is wanted.
const MIN_SCROLLBACK_BYTES: usize = 1024 * 1024;
/// Most code points one cell's grapheme cluster is read with at once.
const GRAPHEME_STACK: usize = 16;

/// A terminal emulator backed by libghostty-vt.
pub struct GhosttyEmulator {
    terminal: Terminal,
    size: TerminalSize,
}

impl GhosttyEmulator {
    /// Creates an emulator with a `size` screen and `scrollback` lines of
    /// history.
    pub fn new(
        size: TerminalSize,
        scrollback: usize,
    ) -> Result<Self, ghostty_vt::Error> {
        let max_scrollback = match scrollback {
            0 => 0,
            lines => lines
                .saturating_mul(SCROLLBACK_BYTES_PER_LINE)
                .max(MIN_SCROLLBACK_BYTES),
        };
        let mut terminal = Terminal::new(TerminalOptions {
            cols: size.cols,
            rows: size.rows,
            max_scrollback,
        })?;
        terminal.set_scrollback_max_lines(Some(scrollback))?;
        Ok(Self { terminal, size })
    }

    /// A factory for nsh's `provide_context`, so every `Terminal` below
    /// uses libghostty. A terminal libghostty cannot allocate falls back
    /// to nsh's own emulator instead of failing the view.
    pub fn factory() -> TerminalEmulatorFactory {
        TerminalEmulatorFactory::new(|size, scrollback| {
            match GhosttyEmulator::new(size, scrollback) {
                Ok(emulator) => Box::new(emulator),
                Err(error) => {
                    tracing::error!(
                        "libghostty terminal allocation failed, using nsh's \
                         emulator: {}",
                        error
                    );
                    Box::new(VtEmulator::new(size, scrollback))
                }
            }
        })
    }

    /// Reads one cell of row `y`: its text and style, whether it is a
    /// default-styled blank, or `None` for the second half of a wide
    /// character and unreadable cells.
    fn cell(&self, x: u16, y: u32) -> Option<(String, TerminalStyle, bool)> {
        let grid = self
            .terminal
            .grid_ref(Point::Screen(PointCoordinate { x, y }))
            .ok()?;
        let cell = grid.cell().ok()?;
        let wide = cell.wide().unwrap_or(CellWide::Narrow);
        if matches!(wide, CellWide::SpacerTail | CellWide::SpacerHead) {
            return None;
        }

        let mut style = TerminalStyle::default();
        if cell.has_styling().unwrap_or(false)
            && let Ok(styling) = grid.style()
        {
            style.fg = TerminalColorOf(styling.fg_color).into();
            style.bg = TerminalColorOf(styling.bg_color).into();
            style.bold = styling.bold;
            style.dim = styling.faint;
            style.italic = styling.italic;
            style.underline = styling.underline != Underline::None;
            style.strikethrough = styling.strikethrough;
            style.inverse = styling.inverse;
            style.hidden = styling.invisible;
        }

        let mut text = String::new();
        match cell.content_tag().unwrap_or(CellContentTag::Codepoint) {
            // Cells erased with a background color hold only that color.
            CellContentTag::BgColorPalette => {
                if let Ok(index) = cell.bg_color_palette() {
                    style.bg = Some(TerminalColor::Indexed(index.0));
                }
            }
            CellContentTag::BgColorRgb => {
                if let Ok(rgb) = cell.bg_color_rgb() {
                    style.bg = Some(TerminalColor::Rgb(rgb.r, rgb.g, rgb.b));
                }
            }
            CellContentTag::CodepointGrapheme => {
                let mut stack = ['\0'; GRAPHEME_STACK];
                match grid.graphemes(&mut stack) {
                    Ok(len) => {
                        text.extend(stack.get(..len).unwrap_or_default())
                    }
                    Err(ghostty_vt::Error::OutOfSpace { required }) => {
                        let mut heap = vec!['\0'; required];
                        if let Ok(len) = grid.graphemes(&mut heap) {
                            text.extend(heap.get(..len).unwrap_or_default());
                        }
                    }
                    Err(_) => {}
                }
            }
            CellContentTag::Codepoint => {
                if let Some(ch) = cell
                    .codepoint()
                    .ok()
                    .and_then(char::from_u32)
                    .filter(|&ch| ch != '\0')
                {
                    text.push(ch);
                }
            }
        }
        if text.is_empty() {
            text.push(' ');
        }
        let blank = text == " "
            && wide == CellWide::Narrow
            && style == TerminalStyle::default();
        Some((text, style, blank))
    }
}

/// A libghostty color as nsh's; `None` is the default color.
struct TerminalColorOf(StyleColor);

impl From<TerminalColorOf> for Option<TerminalColor> {
    fn from(TerminalColorOf(color): TerminalColorOf) -> Self {
        match color {
            StyleColor::None => None,
            StyleColor::Palette(index) => Some(TerminalColor::Indexed(index.0)),
            StyleColor::Rgb(rgb) => {
                Some(TerminalColor::Rgb(rgb.r, rgb.g, rgb.b))
            }
        }
    }
}

/// Builds a line's runs, merging neighbours of one style and leaving out
/// trailing default blanks.
#[derive(Default)]
struct LineRuns {
    runs: Vec<TerminalRun>,
    /// Default blanks seen since the last other cell; written only if
    /// something follows them.
    blanks: usize,
}

impl LineRuns {
    /// Adds one cell.
    fn push(&mut self, text: &str, style: TerminalStyle, blank: bool) {
        if blank {
            self.blanks += 1;
            return;
        }
        if self.blanks > 0 {
            let spaces = " ".repeat(std::mem::take(&mut self.blanks));
            self.append(&spaces, TerminalStyle::default());
        }
        self.append(text, style);
    }

    /// Appends `text` to the last run when it has `style`, else as a new
    /// run.
    fn append(&mut self, text: &str, style: TerminalStyle) {
        match self.runs.last_mut() {
            Some(last) if last.style == style => last.text.push_str(text),
            _ => self.runs.push(TerminalRun::new(text, style)),
        }
    }
}

impl TerminalEmulator for GhosttyEmulator {
    fn feed(&mut self, bytes: &[u8]) {
        self.terminal.vt_write(bytes);
    }

    fn resize(&mut self, size: TerminalSize) {
        if let Err(error) = self.terminal.resize(size.cols, size.rows, 0, 0) {
            tracing::warn!(
                "resizing terminal to {}x{} failed: {}",
                size.cols,
                size.rows,
                error
            );
            return;
        }
        self.size = size;
    }

    fn line_count(&self) -> usize {
        self.terminal
            .total_rows()
            .unwrap_or(usize::from(self.size.rows))
    }

    fn line(&self, index: usize) -> TerminalLine {
        let Ok(y) = u32::try_from(index) else {
            return TerminalLine::default();
        };
        if index >= self.line_count() {
            return TerminalLine::default();
        }
        let cols = self.terminal.cols().unwrap_or(self.size.cols);
        let mut runs = LineRuns::default();
        for x in 0..cols {
            if let Some((text, style, blank)) = self.cell(x, y) {
                runs.push(&text, style, blank);
            }
        }
        TerminalLine::new(runs.runs)
    }

    fn cursor(&self) -> Option<TerminalCursor> {
        self.terminal
            .is_cursor_visible()
            .unwrap_or(true)
            .then(|| self.cursor_position())
    }

    fn cursor_position(&self) -> TerminalCursor {
        let mut cursor = TerminalCursor::default();
        cursor.col = self.terminal.cursor_x().unwrap_or(0);
        cursor.row = self.terminal.cursor_y().unwrap_or(0);
        cursor
    }

    fn take_events(&mut self) -> Vec<TerminalEmulatorEvent> {
        self.terminal
            .events()
            .filter_map(|event| match event {
                Event::TitleChanged(title) => {
                    Some(TerminalEmulatorEvent::Title(title))
                }
                Event::Bell => Some(TerminalEmulatorEvent::Bell),
                // Answers to the program's queries (cursor position, ...).
                Event::PtyWrite(bytes) => {
                    Some(TerminalEmulatorEvent::Reply(bytes))
                }
                _ => None,
            })
            .collect()
    }

    fn modes(&self) -> TerminalModes {
        let mut modes = TerminalModes::default();
        modes.application_cursor =
            self.terminal.mode(Mode::DECCKM).unwrap_or(false);
        modes.bracketed_paste =
            self.terminal.mode(Mode::BRACKETED_PASTE).unwrap_or(false);
        modes
    }
}
