//! Alacritty is used as a bounded, windowless terminal. This is a view of
//! one BurnOS job. No renderer, global terminal session or system clipboard.
use alacritty_terminal::{
    Term,
    event::VoidListener,
    grid::Dimensions,
    index::{Column, Line},
    term::{Config, Osc52, TermMode, cell::Flags},
    vte::ansi::Processor,
};

pub(crate) const ROWS: usize = 24;
pub(crate) const COLS: usize = 96;

struct Size;
impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        ROWS
    }
    fn screen_lines(&self) -> usize {
        ROWS
    }
    fn columns(&self) -> usize {
        COLS
    }
}

pub(super) struct Screen {
    terminal: Term<VoidListener>,
    decoder: Processor,
}
impl Default for Screen {
    fn default() -> Self {
        let config = Config {
            scrolling_history: 0,
            osc52: Osc52::Disabled,
            ..Config::default()
        };
        Self {
            terminal: Term::new(config, &Size, VoidListener),
            decoder: Processor::new(),
        }
    }
}
impl Screen {
    pub(super) fn feed(&mut self, bytes: &[u8]) {
        self.decoder.advance(&mut self.terminal, bytes);
    }
    pub(super) fn finish(&mut self) {
        self.decoder.stop_sync(&mut self.terminal);
    }
    pub(super) fn cursor(&self) -> (i32, usize, bool, bool) {
        let point = self.terminal.grid().cursor.point;
        (
            point.line.0,
            point.column.0,
            self.terminal.mode().contains(TermMode::SHOW_CURSOR),
            self.terminal.mode().contains(TermMode::ALT_SCREEN),
        )
    }
    pub(super) fn flush_timeout(&mut self) -> bool {
        if self
            .decoder
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|when| when <= std::time::Instant::now())
        {
            self.finish();
            return true;
        }
        false
    }
    pub(super) fn application_keys(&self) -> bool {
        self.terminal.mode().contains(TermMode::APP_CURSOR)
    }
    pub(super) fn snapshot(&self) -> String {
        let mut view = String::with_capacity(ROWS * COLS);
        let grid = self.terminal.grid();
        let mut line = String::with_capacity(COLS);
        let mut highlight = false;
        let cursor = self.cursor();
        for row in 0..ROWS {
            let cells = &grid[Line(row as i32)];
            let mut wrap = false;
            for col in 0..COLS {
                let cell = &cells[Column(col)];
                if cell.flags.contains(Flags::WRAPLINE) {
                    wrap = true
                }
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                if cell.flags.contains(Flags::HIDDEN) || cell.c.is_control() {
                    line.push(' ');
                    continue;
                }
                if !cell.c.is_whitespace() && cell.flags.contains(Flags::INVERSE) {
                    highlight = true
                }
                line.push(cell.c);
                if let Some(extra) = cell.zerowidth() {
                    line.extend(extra.iter().take(8))
                }
            }
            if !wrap || row + 1 == ROWS {
                let s = line.trim_end();
                if !s.is_empty() {
                    if !view.is_empty() {
                        view.push('\n')
                    }
                    if highlight {
                        view.push_str("▸ ")
                    } else if cursor.3 && cursor.2 && cursor.0 == row as i32 {
                        view.push_str("› ")
                    }
                    view.push_str(s);
                }
                highlight = false;
                line.clear();
            }
        }
        view
    }
}
