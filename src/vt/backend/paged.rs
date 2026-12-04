//! Single-pass cell engine for the framed, filtered VT display stream.

mod format;
mod grid;
mod input;
mod pages;
mod style;

use unicode_width::UnicodeWidthChar as _;

use crate::PtySize;
use crate::vt::{
    CursorStyle, DisplayMetrics, InputModes, MouseProtocolEncoding, MouseProtocolMode,
    ScreenCursor, ScrollbackPage,
};

use self::grid::Grid;
use self::input::Modes;
use self::style::{Style, number};
use super::{
    BackendFrame, BackendUpdate, HISTORY_BYTES, HISTORY_LINES, PAGE_LINES, VtBackend,
    VtBackendError, VtInput, VtRenderDamage, VtRenderRow,
};

const SYNCHRONIZED_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

pub(in crate::vt) struct PagedBackend {
    main: Grid,
    alternate: Option<Grid>,
    active: Screen,
    size: PtySize,
    style: Style,
    shape: CursorStyle,
    show_cursor: bool,
    inputs: InputModes,
    modes: Modes,
    graphemes: bool,
    held: Option<SynchronizedOutput>,
    sync_overflow: bool,
    responses: Vec<Vec<u8>>,
    last_printed: Option<char>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Screen {
    Main,
    Alternate,
}

struct SynchronizedOutput {
    visible: String,
    bytes: usize,
}

fn default_inputs() -> InputModes {
    InputModes {
        application_cursor: false,
        application_keypad: false,
        bracketed_paste: false,
        mouse_mode: MouseProtocolMode::None,
        mouse_encoding: MouseProtocolEncoding::Default,
    }
}

impl PagedBackend {
    pub(in crate::vt) fn new(size: PtySize) -> Self {
        Self {
            main: Grid::new(size, true),
            alternate: None,
            active: Screen::Main,
            size,
            style: Style::default(),
            shape: CursorStyle::Default,
            show_cursor: true,
            inputs: default_inputs(),
            modes: Modes::default(),
            graphemes: false,
            held: None,
            sync_overflow: false,
            responses: Vec::new(),
            last_printed: None,
        }
    }

    #[inline]
    fn grid(&self) -> &Grid {
        match self.active {
            Screen::Main => &self.main,
            Screen::Alternate => self.alternate.as_ref().expect("active alternate grid"),
        }
    }

    #[inline]
    fn grid_mut(&mut self) -> &mut Grid {
        match self.active {
            Screen::Main => &mut self.main,
            Screen::Alternate => self.alternate.as_mut().expect("active alternate grid"),
        }
    }

    fn cursor(&self) -> ScreenCursor {
        let grid = self.grid();
        ScreenCursor {
            row: grid.pos.row as u16,
            col: grid.pos.col.min(grid.cols - 1) as u16,
            visible: self.show_cursor,
            style: self.shape,
        }
    }

    fn account_held(&mut self, bytes: usize) {
        if let Some(held) = self.held.as_mut() {
            held.bytes = held.bytes.saturating_add(bytes);
            self.sync_overflow |= held.bytes > SYNCHRONIZED_OUTPUT_BYTES;
        }
    }

    fn print(&mut self, c: char) {
        let Some(width) = c.width() else { return };
        if !(self.graphemes && self.grid_mut().join_cluster(c)) {
            let style = self.style;
            self.grid_mut().scalar(c, width, style);
        }
        self.last_printed = Some(c);
    }

    fn fill(&self) -> Style {
        let mut fill = Style::default();
        fill.bg = self.style.bg;
        fill
    }

    #[cold]
    #[inline(never)]
    fn control(&mut self, byte: u8) {
        match byte {
            b'\r' => self.grid_mut().pos.col = 0,
            b'\n' | 0x0b | 0x0c => {
                let fill = self.fill();
                self.grid_mut().line_feed(fill);
            }
            0x08 => self.grid_mut().delta_col(-1),
            b'\t' => {
                let grid = self.grid_mut();
                grid.pos.col = ((grid.pos.col / 8 + 1) * 8).min(grid.cols - 1);
            }
            _ => {}
        }
    }

    #[cold]
    #[inline(never)]
    fn escape(&mut self, byte: u8) {
        match byte {
            b'=' => self.inputs.application_keypad = true,
            b'>' => self.inputs.application_keypad = false,
            b'7' => {
                let style = self.style;
                self.grid_mut().save(style);
            }
            b'8' => self.style = self.grid_mut().restore(),
            b'M' => {
                let fill = self.fill();
                self.grid_mut().reverse_index(fill);
            }
            // Renderer resets the model before publishing RIS.
            _ => {}
        }
    }

    #[cold]
    #[inline(never)]
    fn alt_mode(&mut self, mode: u16, enabled: bool) {
        match (enabled, self.active) {
            (true, Screen::Main) => {
                if mode == 1049 {
                    self.main.save(self.style);
                }
                let grid = self
                    .alternate
                    .get_or_insert_with(|| Grid::new(self.size, false));
                if mode == 1049 {
                    grid.reset(Style::default());
                }
                grid.damage.full = true;
                self.active = Screen::Alternate;
            }
            (false, Screen::Alternate) => {
                if mode == 1047 {
                    self.grid_mut().reset(Style::default());
                }
                if mode == 1049 {
                    self.style = self.main.restore();
                }
                self.main.damage.full = true;
                self.active = Screen::Main;
            }
            _ => {}
        }
    }

    fn report_mode(&self, mode: u16) -> Option<bool> {
        match mode {
            1 => Some(self.inputs.application_cursor),
            6 => Some(self.grid().origin),
            9 => Some(self.inputs.mouse_mode == MouseProtocolMode::Press),
            25 => Some(self.show_cursor),
            47 | 1047 | 1049 => Some(self.alternate_screen()),
            1000 => Some(self.inputs.mouse_mode == MouseProtocolMode::PressRelease),
            1002 => Some(self.inputs.mouse_mode == MouseProtocolMode::ButtonMotion),
            1003 => Some(self.inputs.mouse_mode == MouseProtocolMode::AnyMotion),
            1005 => Some(self.inputs.mouse_encoding == MouseProtocolEncoding::Utf8),
            1006 => Some(self.inputs.mouse_encoding == MouseProtocolEncoding::Sgr),
            2004 => Some(self.inputs.bracketed_paste),
            2027 => Some(self.graphemes),
            _ => self.modes.report(mode),
        }
    }

    fn erase_display(&mut self, mode: usize) {
        let fill = self.fill();
        let grid = self.grid_mut();
        let row = grid.pos.row;
        let col = grid.pos.col.min(grid.cols - 1);
        match mode {
            0 => {
                grid.cursor_erase(col..grid.cols, fill);
                grid.erase_rows(row + 1..grid.rows(), fill);
            }
            1 => {
                grid.erase_rows(0..row, fill);
                grid.cursor_erase(0..col + 1, fill);
            }
            2 => grid.erase_rows(0..grid.rows(), fill),
            // The shared renderer handles scrollback erasure separately.
            _ => {}
        }
    }

    #[cold]
    #[inline(never)]
    fn control_csi(&mut self, command: u8, parameters: &[u8]) {
        let params = parameters.strip_prefix(b"?").unwrap_or(parameters);
        let mut numbers = params.split(|b| *b == b';');
        let first = numbers
            .next()
            .and_then(number)
            .map(usize::from)
            .unwrap_or(0);
        let count = first.max(1);
        let fill = self.fill();
        match command {
            b'@' => self.grid_mut().move_cells(count, true, fill),
            b'A' => self.grid_mut().delta_row(-(count as isize)),
            b'B' => self.grid_mut().delta_row(count as isize),
            b'C' => self.grid_mut().delta_col(count as isize),
            b'D' => self.grid_mut().delta_col(-(count as isize)),
            b'E' | b'F' => {
                let grid = self.grid_mut();
                grid.delta_row(if command == b'E' {
                    count as isize
                } else {
                    -(count as isize)
                });
                grid.pos.col = 0;
            }
            b'G' | b'`' => {
                let grid = self.grid_mut();
                grid.pos.col = (count - 1).min(grid.cols - 1);
            }
            b'H' | b'f' => {
                let col = numbers
                    .next()
                    .and_then(number)
                    .map(usize::from)
                    .unwrap_or(0);
                self.grid_mut().place(count - 1, col.saturating_sub(1));
            }
            b'J' => self.erase_display(first),
            b'K' => {
                let grid = self.grid_mut();
                let col = grid.pos.col.min(grid.cols - 1);
                match first {
                    0 => grid.cursor_erase(col..grid.cols, fill),
                    1 => grid.cursor_erase(0..col + 1, fill),
                    2 => grid.cursor_erase(0..grid.cols, fill),
                    _ => {}
                }
            }
            b'L' | b'M' => {
                let grid = self.grid_mut();
                if grid.region.contains(&grid.pos.row) {
                    if command == b'L' {
                        grid.scroll_down(grid.pos.row, count, fill);
                    } else {
                        grid.scroll_up(grid.pos.row, count, fill);
                    }
                }
            }
            b'P' => self.grid_mut().move_cells(count, false, fill),
            b'S' => {
                let grid = self.grid_mut();
                grid.scroll_up(grid.region.start, count, fill);
            }
            b'T' => {
                let grid = self.grid_mut();
                grid.scroll_down(grid.region.start, count, fill);
            }
            b'X' => {
                let grid = self.grid_mut();
                if grid.pos.col < grid.cols {
                    grid.cursor_erase(grid.pos.col..(grid.pos.col + count).min(grid.cols), fill);
                }
            }
            b'b' => {
                if let Some(c) = self.last_printed {
                    for _ in 0..count {
                        self.print(c);
                    }
                }
            }
            b'd' => self.grid_mut().row_absolute(count - 1),
            b'q' => {
                self.shape = match params.strip_suffix(b" ").and_then(number).unwrap_or(0) {
                    1 => CursorStyle::BlinkBlock,
                    2 => CursorStyle::SteadyBlock,
                    3 => CursorStyle::BlinkUnderline,
                    4 => CursorStyle::SteadyUnderline,
                    5 => CursorStyle::BlinkVerticalBar,
                    6 => CursorStyle::SteadyVerticalBar,
                    _ => CursorStyle::Default,
                };
            }
            b'r' => {
                let grid = self.grid_mut();
                let bottom = numbers
                    .next()
                    .and_then(number)
                    .map(usize::from)
                    .unwrap_or(0);
                grid.set_region(count - 1, if bottom == 0 { grid.rows() } else { bottom });
            }
            b'u' if params.is_empty() => self.style = self.grid_mut().restore(),
            _ => {}
        }
    }
}

impl VtBackend for PagedBackend {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        self.account_held(bytes.len());
        if let [0x1b, cmd] = bytes {
            self.escape(*cmd);
            return;
        }
        while let Some((&first, rest)) = bytes.split_first() {
            if matches!(first, b' '..=b'~') {
                let len = printable_prefix(bytes);
                let style = self.style;
                self.grid_mut().ascii(&bytes[..len], style);
                self.last_printed = Some(char::from(bytes[len - 1]));
                bytes = &bytes[len..];
            } else if first < b' ' {
                self.control(first);
                bytes = rest;
            } else {
                let width = match first {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => 1,
                };
                let chunk = bytes.get(..width).unwrap_or(bytes);
                if let Some(c) = std::str::from_utf8(chunk)
                    .ok()
                    .and_then(|text| text.chars().next())
                {
                    self.print(c);
                }
                bytes = &bytes[chunk.len()..];
            }
        }
    }

    #[inline]
    fn write_csi(&mut self, body: &[u8]) {
        self.account_held(body.len() + 2);
        let Some((&command, params)) = body.split_last() else {
            return;
        };
        match command {
            b'm' => self.style.apply(params),
            b'h' | b'l' => {} // before_mode applies typed mode changes under shared policy.
            _ => self.control_csi(command, params),
        }
    }

    fn write_query(&mut self, body: &[u8]) {
        if let Some(mode) = body
            .strip_prefix(b"?")
            .and_then(|bytes| bytes.strip_suffix(b"$p"))
            .and_then(number)
        {
            let status = self
                .report_mode(mode)
                .map_or(0, |state| if state { 1 } else { 2 });
            self.responses
                .push(format!("\x1b[?{mode};{status}$y").into_bytes());
        }
    }

    fn before_mode(&mut self, mode: u16, enabled: bool) {
        match mode {
            1 => self.inputs.application_cursor = enabled,
            6 => {
                let grid = self.grid_mut();
                grid.origin = enabled;
                grid.place(0, 0);
            }
            9 | 1000 | 1002 | 1003 => {
                let tracking = match mode {
                    9 => MouseProtocolMode::Press,
                    1000 => MouseProtocolMode::PressRelease,
                    1002 => MouseProtocolMode::ButtonMotion,
                    _ => MouseProtocolMode::AnyMotion,
                };
                if enabled {
                    self.inputs.mouse_mode = tracking;
                } else if self.inputs.mouse_mode == tracking {
                    self.inputs.mouse_mode = MouseProtocolMode::None;
                }
            }
            25 => self.show_cursor = enabled,
            47 | 1047 | 1049 => self.alt_mode(mode, enabled),
            1005 | 1006 => {
                let encoding = if mode == 1005 {
                    MouseProtocolEncoding::Utf8
                } else {
                    MouseProtocolEncoding::Sgr
                };
                if enabled {
                    self.inputs.mouse_encoding = encoding;
                } else if self.inputs.mouse_encoding == encoding {
                    self.inputs.mouse_encoding = MouseProtocolEncoding::Default;
                }
            }
            1016 if enabled => self.inputs.mouse_encoding = MouseProtocolEncoding::Default,
            2004 => self.inputs.bracketed_paste = enabled,
            2026 => match (enabled, self.modes.synchronized()) {
                (true, false) => {
                    self.held = Some(SynchronizedOutput {
                        visible: format::visible(self.grid()),
                        bytes: 0,
                    })
                }
                (false, true) => self.held = None,
                _ => {}
            },
            2027 => self.graphemes = enabled,
            _ => {}
        }
        self.modes.set(mode, enabled);
    }

    fn clear_scrollback(&mut self) {
        self.main.pages.clear_history();
    }

    fn reset(&mut self) {
        self.main.pages.clear_history();
        self.main.reset(Style::default());
        self.alternate = None;
        self.active = Screen::Main;
        self.style = Style::default();
        self.shape = CursorStyle::Default;
        self.show_cursor = true;
        self.inputs = default_inputs();
        self.modes = Modes::default();
        self.graphemes = false;
        self.held = None;
        self.last_printed = None;
    }

    fn flush(&mut self) -> Result<Vec<Vec<u8>>, VtBackendError> {
        if self.sync_overflow {
            return Err(VtBackendError::Native(
                "synchronized output exceeds the replay budget".into(),
            ));
        }
        Ok(std::mem::take(&mut self.responses))
    }

    fn resize(&mut self, size: PtySize, _: DisplayMetrics) -> Result<(), VtBackendError> {
        self.main.resize(size);
        if let Some(alternate) = &mut self.alternate {
            alternate.resize(size);
        }
        self.size = size;
        Ok(())
    }

    fn cursor_position(&self) -> (u16, u16) {
        let pos = self.grid().pos;
        (pos.row as u16, pos.col as u16)
    }

    fn alternate_screen(&self) -> bool {
        self.active == Screen::Alternate
    }
    fn bracketed_paste(&self) -> bool {
        self.inputs.bracketed_paste
    }
    fn can_snapshot(&self) -> bool {
        !self.modes.synchronized()
    }

    fn frame(&self, _: PtySize) -> Result<BackendFrame, VtBackendError> {
        use std::io::Write as _;
        let grid = self.grid();
        let mut cells = Vec::with_capacity(grid.cols * grid.rows());
        let mut wrapped_rows = Vec::with_capacity(grid.rows());
        for row in 0..grid.rows() {
            let view = grid.source(row);
            wrapped_rows.push(view.wrapped());
            cells.extend((0..grid.cols).map(|col| view.screen_cell(col)));
        }
        let mut ansi = Vec::new();
        if self.alternate_screen() {
            format::grid_ansi(&self.main, &mut ansi);
            ansi.extend_from_slice(b"\x1b[?1049h");
        }
        format::grid_ansi(grid, &mut ansi);
        self.style.format(&mut ansi);
        ansi.extend_from_slice(if self.show_cursor {
            b"\x1b[?25h"
        } else {
            b"\x1b[?25l"
        });
        ansi.extend_from_slice(if self.inputs.application_keypad {
            b"\x1b="
        } else {
            b"\x1b>"
        });
        ansi.extend_from_slice(if self.inputs.application_cursor {
            b"\x1b[?1h"
        } else {
            b"\x1b[?1l"
        });
        ansi.extend_from_slice(if self.inputs.bracketed_paste {
            b"\x1b[?2004h"
        } else {
            b"\x1b[?2004l"
        });
        ansi.extend_from_slice(if self.graphemes {
            b"\x1b[?2027h"
        } else {
            b"\x1b[?2027l"
        });
        ansi.extend_from_slice(b"\x1b[?9;1000;1002;1003;1005;1006l");
        let mouse_mode = match self.inputs.mouse_mode {
            MouseProtocolMode::None => 0,
            MouseProtocolMode::Press => 9,
            MouseProtocolMode::PressRelease => 1000,
            MouseProtocolMode::ButtonMotion => 1002,
            MouseProtocolMode::AnyMotion => 1003,
        };
        if mouse_mode != 0 {
            write!(&mut ansi, "\x1b[?{mouse_mode}h").expect("Vec write");
        }
        match self.inputs.mouse_encoding {
            MouseProtocolEncoding::Default => {}
            MouseProtocolEncoding::Utf8 => ansi.extend_from_slice(b"\x1b[?1005h"),
            MouseProtocolEncoding::Sgr => ansi.extend_from_slice(b"\x1b[?1006h"),
        }
        self.modes.append_ansi(&mut ansi);
        write!(&mut ansi, "\x1b[{} q", format::cursor_style(self.shape)).expect("Vec write");
        Ok(BackendFrame {
            cells,
            wrapped_rows,
            cursor: self.cursor(),
            input_modes: self.inputs,
            ansi,
        })
    }

    fn render_update(&mut self, _: PtySize) -> Result<BackendUpdate, VtBackendError> {
        let cursor = self.cursor();
        let input_modes = self.inputs;
        let held = self.modes.synchronized();
        let grid = self.grid_mut();
        let rows: Vec<_> = (0..grid.rows())
            .filter(|&row| !held && grid.damage.contains(row))
            .map(|row| {
                let view = grid.source(row);
                VtRenderRow {
                    row: row as u16,
                    wrapped: view.wrapped(),
                    cells: (0..grid.cols).map(|col| view.screen_cell(col)).collect(),
                }
            })
            .collect();
        let damage = if held || rows.is_empty() {
            VtRenderDamage::None
        } else if grid.damage.full {
            VtRenderDamage::Full
        } else {
            VtRenderDamage::Rows
        };
        if !held {
            grid.damage.clear();
        }
        Ok(BackendUpdate {
            damage,
            rows,
            cursor,
            input_modes,
        })
    }

    fn visible_text(&self) -> Result<String, VtBackendError> {
        Ok(self
            .held
            .as_ref()
            .map_or_else(|| format::visible(self.grid()), |held| held.visible.clone()))
    }

    fn history_tail(&self, limit: usize) -> Result<String, VtBackendError> {
        Ok(format::history_tail(&self.main.pages, limit))
    }

    fn fetch_scrollback(
        &self,
        before: u64,
        limit: usize,
    ) -> Result<ScrollbackPage, VtBackendError> {
        Ok(format::scrollback(&self.main.pages, before, limit))
    }

    fn encode_input(
        &mut self,
        input: &[VtInput],
        size: PtySize,
        metrics: DisplayMetrics,
    ) -> Result<Vec<u8>, VtBackendError> {
        self.modes.encode(input, self.inputs, size, metrics)
    }
}

#[inline]
fn printable_prefix(bytes: &[u8]) -> usize {
    const HIGH: u64 = u64::from_le_bytes([0x80; 8]);
    const SPACE: u64 = u64::from_le_bytes([b' '; 8]);
    const DEL: u64 = u64::from_le_bytes([0x7f; 8]);
    let (words, tail) = bytes.as_chunks::<8>();
    for (index, &word) in words.iter().enumerate() {
        let word = u64::from_le_bytes(word);
        let lanes = word | HIGH;
        let allowed = lanes.wrapping_sub(SPACE) & !lanes.wrapping_sub(DEL);
        let stop = HIGH & (word | !allowed);
        if stop != 0 {
            return index * 8 + stop.trailing_zeros() as usize / 8;
        }
    }
    words.len() * 8
        + tail
            .iter()
            .position(|b| !(b' '..=b'~').contains(b))
            .unwrap_or(tail.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vt::{Vt, VtBackendKind};

    fn candidate(cols: u16, rows: u16) -> Vt {
        Vt::with_backend(PtySize { cols, rows }, VtBackendKind::Rust).unwrap()
    }

    #[test]
    fn bulk_ascii_and_fragmented_input_produce_identical_pages() {
        let mut bulk = candidate(80, 3);
        let mut split = candidate(80, 3);
        let line = b"\x1b[31mabcdefghijklmnopqrstuvwxyz ABCDEFGHIJKLMNOPQRSTUVWXYZ01234567890123456789\x1b[0m\r\n";
        let lines = line.repeat(190);
        bulk.feed(&lines);
        for chunk in lines.chunks(7) {
            split.feed(chunk);
        }
        assert_eq!(bulk.snapshot(), split.snapshot());
        assert_eq!(
            bulk.fetch_scrollback(u64::MAX, 100),
            split.fetch_scrollback(u64::MAX, 100)
        );
    }

    #[test]
    fn a_history_pin_expires_wholly_on_page_eviction() {
        let mut backend = PagedBackend::new(PtySize { cols: 4, rows: 2 });
        backend.write(b"abcd\r\nefgh\r\nijkl");
        let pin = backend.main.pages.history(0).unwrap();
        assert!(backend.main.pages.resolve(pin).is_some());
        backend.write(&b"\r\nrow".repeat(HISTORY_LINES + 100));
        assert!(backend.main.pages.resolve(pin).is_none());
        assert!(backend.main.pages.history_start() > 0);
    }

    #[test]
    fn snapshots_do_not_consume_pending_dirty_rows() {
        let mut vt = candidate(24, 6);
        assert_eq!(
            vt.render_update().unwrap().unwrap().damage,
            VtRenderDamage::Full
        );
        vt.feed(b"\x1b[?2026h\x1b[2;1Hone");
        assert!(vt.snapshot().is_none());
        assert!(vt.render_update().unwrap().is_none());
        vt.feed(b"\x1b[3;1Htwo\x1b[?2026l");
        assert!(vt.snapshot().is_some());
        let update = vt.render_update().unwrap().unwrap();
        assert_eq!(update.damage, VtRenderDamage::Rows);
        assert_eq!(
            update.rows.iter().map(|row| row.row).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(vt.render_update().unwrap().is_none());
    }

    #[cfg(feature = "ghostty-vt")]
    fn oracle(cols: u16, rows: u16, scenario: impl Fn(&mut Vt)) -> (Vt, Vt) {
        let mut left = candidate(cols, rows);
        let mut right = Vt::with_backend(PtySize { cols, rows }, VtBackendKind::Ghostty).unwrap();
        scenario(&mut left);
        scenario(&mut right);
        (left, right)
    }

    #[cfg(feature = "ghostty-vt")]
    fn logical_snapshot(snapshot: &crate::vt::VtSnapshot) -> String {
        let cols = usize::from(snapshot.size.cols);
        let mut output = String::new();
        for (cells, &wrapped) in snapshot
            .cells
            .chunks_exact(cols)
            .zip(&snapshot.wrapped_rows)
        {
            let end = cells
                .iter()
                .rposition(|cell| !cell.text.is_empty())
                .map_or(0, |i| i + 1);
            let mut row = String::new();
            for cell in &cells[..end] {
                if !cell.wide_continuation {
                    row.push_str(if cell.text.is_empty() {
                        " "
                    } else {
                        &cell.text
                    });
                }
            }
            output.push_str(if wrapped { &row } else { row.trim_end() });
            if !wrapped {
                output.push('\n');
            }
        }
        output.truncate(output.trim_end_matches('\n').len());
        output
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn oracle_agrees_on_margins_cjk_alternate_sgr_and_saved_cursor() {
        for input in [
            b"abcde".as_slice(),
            "abcde界Z".as_bytes(),
            b"top\r\nold\r\nhere\r\nbot\x1b[2;4r\x1b[4;1H\nnext",
            b"main\x1b7\x1b[?1049h\x1b[2J\x1b[Halto\x1b[?1049l\x1b8!",
            b"\x1b[31mR\x1b[38;2;7;23;41mT\x1b7\x1b[3;2H\x1b[0mtemp\x1b8S",
        ] {
            let (left, right) = oracle(6, 6, |vt| {
                for chunk in input.chunks(3) {
                    vt.feed(chunk);
                }
            });
            let a = left.snapshot().unwrap();
            let b = right.snapshot().unwrap();
            assert_eq!(
                left.read_screen(0).visible_text,
                logical_snapshot(&b),
                "{input:?}"
            );
            assert_eq!(
                (a.cursor.row, a.cursor.col),
                (b.cursor.row, b.cursor.col),
                "{input:?}"
            );
            assert_eq!(a.wrapped_rows, b.wrapped_rows, "{input:?}");
            for (one, two) in a.cells.iter().zip(&b.cells) {
                if one.text.is_empty() && two.text.is_empty() {
                    continue;
                }
                assert_eq!(one, two, "{input:?}");
            }
        }
    }

    #[cfg(feature = "ghostty-vt")]
    #[test]
    fn oracle_agrees_on_logical_resize_and_mode_2027_clusters() {
        let (left, right) = oracle(6, 6, |vt| {
            vt.feed(b"abcdefghij");
            vt.resize(PtySize { cols: 4, rows: 6 });
        });
        let a = left.snapshot().unwrap();
        let b = right.snapshot().unwrap();
        assert_eq!(left.read_screen(0).visible_text, logical_snapshot(&b));
        assert_eq!(a.wrapped_rows, b.wrapped_rows);
        assert_eq!((a.cursor.row, a.cursor.col), (b.cursor.row, b.cursor.col));
        let (left, right) = oracle(16, 6, |vt| {
            vt.feed(b"\x1b[?2027h");
            for fragment in "🧑‍🔬🇨🇳e\u{301}".as_bytes().chunks(2) {
                vt.feed(fragment);
            }
        });
        assert_eq!(
            left.read_screen(0).visible_text,
            right.read_screen(0).visible_text
        );
        let a = left.snapshot().unwrap();
        let b = right.snapshot().unwrap();
        assert_eq!((a.cursor.row, a.cursor.col), (b.cursor.row, b.cursor.col));
        assert_eq!(a.cells, b.cells);
    }
}
