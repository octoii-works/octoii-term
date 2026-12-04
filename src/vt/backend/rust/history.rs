use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Write as _};
use std::mem::size_of;

use unicode_width::UnicodeWidthChar as _;

use crate::vt::{Color, ScrollbackLine, ScrollbackPage};

use super::{HISTORY_BYTES, HISTORY_LINES, PAGE_LINES};

const ROWS_PER_PAGE: usize = 64;
const CELLS_PER_PAGE: usize = 4096;
const COLOR_RGB: u32 = 1 << 24;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
struct Style {
    foreground: u32,
    background: u32,
    flags: u8,
}

const BOLD: u8 = 1;
const DIM: u8 = 2;
const ITALIC: u8 = 4;
const UNDERLINE: u8 = 8;
const INVERSE: u8 = 16;

impl Style {
    fn apply_sgr(&mut self, params: &[u16]) {
        let mut params = params.iter().copied();
        while let Some(param) = params.next() {
            match param {
                0 => *self = Self::default(),
                1 => self.flags = (self.flags & !DIM) | BOLD,
                2 => self.flags = (self.flags & !BOLD) | DIM,
                3 => self.flags |= ITALIC,
                4 => self.flags |= UNDERLINE,
                7 => self.flags |= INVERSE,
                22 => self.flags &= !(BOLD | DIM),
                23 => self.flags &= !ITALIC,
                24 => self.flags &= !UNDERLINE,
                27 => self.flags &= !INVERSE,
                30..=37 => self.foreground = u32::from(param - 30) + 1,
                40..=47 => self.background = u32::from(param - 40) + 1,
                90..=97 => self.foreground = u32::from(param - 90 + 8) + 1,
                100..=107 => self.background = u32::from(param - 100 + 8) + 1,
                39 => self.foreground = 0,
                49 => self.background = 0,
                38 | 48 => {
                    let color = match params.next() {
                        Some(5) => params.next().map(|index| u32::from(index) + 1),
                        Some(2) => {
                            let rgb = [params.next(), params.next(), params.next()];
                            match rgb {
                                [Some(red), Some(green), Some(blue)] => Some(
                                    COLOR_RGB
                                        | (u32::from(red) << 16)
                                        | (u32::from(green) << 8)
                                        | u32::from(blue),
                                ),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some(color) = color {
                        if param == 38 {
                            self.foreground = color;
                        } else {
                            self.background = color;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn write_ansi(self, output: &mut String) {
        output.push_str("\x1b[0");
        write_color(output, self.foreground, 38);
        write_color(output, self.background, 48);
        for (flag, parameter) in [
            (BOLD, '1'),
            (DIM, '2'),
            (ITALIC, '3'),
            (UNDERLINE, '4'),
            (INVERSE, '7'),
        ] {
            if self.flags & flag != 0 {
                output.push(';');
                output.push(parameter);
            }
        }
        output.push('m');
    }
}

fn write_color(output: &mut String, packed: u32, parameter: u8) {
    let color = match packed {
        0 => Color::Default,
        1..=256 => Color::Idx((packed - 1) as u8),
        rgb => Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8),
    };
    match color {
        Color::Default => {}
        Color::Idx(index) => {
            write!(output, ";{parameter};5;{index}").expect("String writes cannot fail")
        }
        Color::Rgb(red, green, blue) => write!(output, ";{parameter};2;{red};{green};{blue}")
            .expect("String writes cannot fail"),
    }
}

#[derive(Default)]
struct StyleTable {
    ids: HashMap<Style, u16>,
    entries: Vec<StyleEntry>,
}

struct StyleEntry {
    style: Style,
    references: usize,
}

impl StyleTable {
    fn id(&mut self, style: Style) -> u16 {
        *self.ids.entry(style).or_insert_with(|| {
            let id = u16::try_from(self.entries.len()).expect("page style limit");
            self.entries.push(StyleEntry {
                style,
                references: 0,
            });
            id
        })
    }

    fn retain(&mut self, id: u16) {
        self.entries[usize::from(id)].references += 1;
    }

    fn get(&self, id: u16) -> Style {
        let entry = &self.entries[usize::from(id)];
        debug_assert_ne!(entry.references, 0);
        entry.style
    }

    fn bytes(&self) -> usize {
        size_of::<StyleEntry>() * self.entries.capacity()
            + (size_of::<(Style, u16)>() + 1) * self.ids.capacity()
    }
}

/// Single scalars are inline. A cluster is a range in the page's UTF-8 arena.
#[derive(Clone, Copy)]
struct PackedCell {
    glyph: u32,
    style_id: u16,
    cluster_len: u8,
    width: u8,
}

impl PackedCell {
    fn write(self, clusters: &str, output: &mut String) {
        if self.cluster_len == 0 {
            output.push(char::from_u32(self.glyph).expect("packed scalar"));
        } else {
            let from = self.glyph as usize;
            output.push_str(&clusters[from..from + usize::from(self.cluster_len)]);
        }
    }
}

struct Row {
    start: usize,
    end: usize,
    columns: u16,
    wrapped: bool,
}

struct Page {
    first_line: u64,
    rows: Vec<Row>,
    cells: Vec<PackedCell>,
    clusters: String,
    styles: StyleTable,
}

impl Page {
    fn new(first_line: u64) -> Self {
        Self {
            first_line,
            rows: Vec::with_capacity(ROWS_PER_PAGE),
            cells: Vec::new(),
            clusters: String::new(),
            styles: StyleTable::default(),
        }
    }

    fn full(&self) -> bool {
        self.rows.len() >= ROWS_PER_PAGE || self.cells.len() >= CELLS_PER_PAGE
    }

    fn bytes(&self) -> usize {
        size_of::<Self>()
            + size_of::<Row>() * self.rows.capacity()
            + size_of::<PackedCell>() * self.cells.capacity()
            + self.clusters.capacity()
            + self.styles.bytes()
    }

    fn append(&mut self, text: &str, style_id: u16) -> u16 {
        let mut chars = text.chars();
        let Some(first) = chars.next() else { return 0 };
        let width = first.width().unwrap_or(1).max(1) as u8;
        let (glyph, cluster_len) = if chars.next().is_some() {
            let offset = u32::try_from(self.clusters.len()).expect("page cluster arena limit");
            self.clusters.push_str(text);
            (
                offset,
                u8::try_from(text.len()).expect("vt100 cell cluster limit"),
            )
        } else {
            (u32::from(first), 0)
        };
        self.styles.retain(style_id);
        self.cells.push(PackedCell {
            glyph,
            style_id,
            cluster_len,
            width,
        });
        u16::from(width)
    }
}

/// Row numbering in the retained screen, including scrollback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Screen {
    line: u64,
    col: u16,
}

/// Independent of the viewport origin. The page ID is never reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Pin {
    page_id: u64,
    slot: usize,
    col: u16,
}

#[derive(Default)]
pub(super) struct History {
    next_line: u64,
    bytes: usize,
    pages: VecDeque<Page>,
    capture: vt100::capture::BasicFormattedCaptureState,
    style: Style,
    columns: u16,
}

impl History {
    pub(super) fn new(columns: u16) -> Self {
        Self {
            columns,
            ..Self::default()
        }
    }

    pub(super) fn columns(&mut self, columns: u16) {
        self.columns = columns;
    }

    pub(super) fn clear(&mut self) {
        self.pages.clear();
        self.bytes = 0;
        self.capture = Default::default();
        self.style = Style::default();
    }

    pub(super) fn page(&self, before: u64, limit: usize) -> ScrollbackPage {
        let begin = self.oldest_line();
        let end = before.min(self.next_line).max(begin);
        let start = end.saturating_sub(limit.min(PAGE_LINES) as u64).max(begin);
        let lines = self
            .rows(start, end)
            .map(|(line, page, row)| Formatter::line(page, row, line))
            .collect();
        ScrollbackPage {
            lines,
            next_before: (start > begin && start < end).then_some(start),
            truncated: start == begin && begin != 0,
        }
    }

    pub(super) fn tail(&self, limit: usize) -> String {
        let start = self
            .next_line
            .saturating_sub(limit as u64)
            .max(self.oldest_line());
        let mut output = String::new();
        for (line, page, row) in self.rows(start, self.next_line) {
            Formatter::append_plain(page, row, &mut output);
            if !row.wrapped && line + 1 < self.next_line {
                output.push('\n');
            }
        }
        output
    }

    fn rows(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, &Page, &Row)> {
        let first_page = self
            .pin(Screen {
                line: start,
                col: 0,
            })
            .and_then(|pin| self.resolve(pin))
            .map_or(self.pages.len(), |(index, _, _)| index);
        self.pages
            .range(first_page..)
            .take_while(move |page| page.first_line < end)
            .flat_map(move |page| {
                let first = start.saturating_sub(page.first_line) as usize;
                let last = end
                    .saturating_sub(page.first_line)
                    .min(page.rows.len() as u64) as usize;
                page.rows[first..last]
                    .iter()
                    .enumerate()
                    .map(move |(offset, row)| {
                        (page.first_line + (first + offset) as u64, page, row)
                    })
            })
    }

    fn oldest_line(&self) -> u64 {
        self.pages
            .front()
            .map_or(self.next_line, |page| page.first_line)
    }

    fn page_index(&self, line: u64) -> Option<usize> {
        self.pages
            .partition_point(|page| page.first_line <= line)
            .checked_sub(1)
    }

    fn pin(&self, position: Screen) -> Option<Pin> {
        let page = self.pages.get(self.page_index(position.line)?)?;
        let slot = usize::try_from(position.line - page.first_line).ok()?;
        let row = page.rows.get(slot)?;
        if position.col >= row.columns {
            return None;
        }
        let mut col = 0;
        if position.col != 0 {
            for cell in &page.cells[row.start..row.end] {
                let end = col + u16::from(cell.width);
                if position.col < end {
                    return Some(Pin {
                        page_id: page.first_line,
                        slot,
                        col,
                    });
                }
                col = end;
            }
        }
        Some(Pin {
            page_id: page.first_line,
            slot,
            col: position.col,
        })
    }

    fn resolve(&self, pin: Pin) -> Option<(usize, &Page, &Row)> {
        let index = self.page_index(pin.page_id)?;
        let page = self.pages.get(index)?;
        let row = page.rows.get(pin.slot)?;
        (page.first_line == pin.page_id && pin.col < row.columns).then_some((index, page, row))
    }
}

impl vt100::Callbacks for History {
    fn on_scroll(&mut self, contents: vt100::capture::RowContents<'_>, alternate: bool) {
        if alternate {
            return;
        }
        let line = self.next_line;
        self.next_line = line.checked_add(1).expect("scrollback line limit");
        if self.pages.back().is_none_or(Page::full) {
            let page = Page::new(line);
            self.bytes += page.bytes();
            self.pages.push_back(page);
        }
        let last = self.pages.len() - 1;
        let page = &mut self.pages[last];
        let previous_size = page.bytes();
        let start = page.cells.len();
        let mut capture = Capture::new(page, self.style);
        contents
            .write_formatted_basic(&mut capture, &mut self.capture)
            .expect("in-memory capture");
        let (style, hard_break, columns) = (capture.style, capture.hard_break, capture.columns);
        self.style = style;
        let row_index = page.rows.len();
        page.rows.push(Row {
            start,
            end: page.cells.len(),
            columns: self.columns.max(columns),
            wrapped: false,
        });
        self.bytes += page.bytes() - previous_size;
        // vt100's streaming capture emits the separator before the next row.
        if row_index > 0 {
            page.rows[row_index - 1].wrapped = !hard_break;
        } else if last > 0 {
            self.pages[last - 1]
                .rows
                .last_mut()
                .expect("earlier page is nonempty")
                .wrapped = !hard_break;
        }
        while self.pages.len() > 1
            && (self.bytes > HISTORY_BYTES
                || self.next_line - self.oldest_line() > HISTORY_LINES as u64)
        {
            let front = self.pages.pop_front().expect("nonempty history");
            self.bytes -= front.bytes();
        }
    }
}

// Capture is limited to vt100's basic formatter: cells and the formatter's own
// SGR tokens. It does not consume or re-parse arbitrary PTY escape sequences.
struct Capture<'a> {
    page: &'a mut Page,
    style: Style,
    style_id: Option<u16>,
    hard_break: bool,
    columns: u16,
    params: [u16; 16],
    param_count: usize,
    sgr: bool,
}

impl<'a> Capture<'a> {
    fn new(page: &'a mut Page, style: Style) -> Self {
        Self {
            page,
            style,
            style_id: None,
            hard_break: false,
            columns: 0,
            params: [0; 16],
            param_count: 0,
            sgr: false,
        }
    }

    fn cell(&mut self, contents: &str) {
        let style_id = *self
            .style_id
            .get_or_insert_with(|| self.page.styles.id(self.style));
        self.columns += self.page.append(contents, style_id);
    }

    fn finish_sgr(&mut self) {
        self.style.apply_sgr(&self.params[..=self.param_count]);
        self.style_id = None;
        self.sgr = false;
    }
}

impl fmt::Write for Capture<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        match text {
            "\x1b[" => {
                self.sgr = true;
                self.param_count = 0;
                self.params[0] = 0;
            }
            "\x1b[m" | "\x1b[0m" => {
                self.style = Style::default();
                self.style_id = None;
            }
            _ if self.sgr => {
                for byte in text.bytes() {
                    if byte.is_ascii_digit() {
                        let param = &mut self.params[self.param_count];
                        *param = *param * 10 + u16::from(byte - b'0');
                    }
                }
            }
            _ => self.cell(text),
        }
        Ok(())
    }

    fn write_char(&mut self, char: char) -> fmt::Result {
        match char {
            '\n' => self.hard_break = true,
            ';' if self.sgr => {
                self.param_count += 1;
                self.params[self.param_count] = 0;
            }
            'm' if self.sgr => self.finish_sgr(),
            _ => self.cell(char.encode_utf8(&mut [0; 4])),
        }
        Ok(())
    }
}

pub(super) struct Formatter;

impl Formatter {
    pub(super) fn visible(screen: &vt100::Screen) -> String {
        let logical_lines = screen.contents();
        let mut output = String::with_capacity(logical_lines.len());
        for (index, line) in logical_lines.split('\n').enumerate() {
            if index != 0 {
                output.push('\n');
            }
            output.push_str(line.trim_end());
        }
        output.truncate(output.trim_end_matches('\n').len());
        output
    }

    pub(super) fn ansi(screen: &vt100::Screen, inactive: Option<&vt100::Screen>) -> Vec<u8> {
        let mut bytes = Vec::new();
        if let Some(inactive) = inactive {
            bytes.extend_from_slice(inactive.state_formatted().as_bytes());
            bytes.extend_from_slice(b"\x1b[?1049h");
        }
        bytes.extend_from_slice(screen.state_formatted().as_bytes());
        bytes
    }

    fn append_plain(page: &Page, row: &Row, output: &mut String) {
        let initial = output.len();
        for cell in &page.cells[row.start..row.end] {
            cell.write(&page.clusters, output);
        }
        if !row.wrapped {
            let end = initial + output[initial..].trim_end().len();
            output.truncate(end);
        }
    }

    fn line(page: &Page, row: &Row, line: u64) -> ScrollbackLine {
        let mut text = String::new();
        Self::append_plain(page, row, &mut text);
        let mut ansi = String::new();
        let mut current = Style::default();
        for cell in &page.cells[row.start..row.end] {
            let style = page.styles.get(cell.style_id);
            if style != current {
                style.write_ansi(&mut ansi);
                current = style;
            }
            cell.write(&page.clusters, &mut ansi);
        }
        if current != Style::default() {
            ansi.push_str("\x1b[0m");
        }
        ScrollbackLine { line, text, ansi }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parser() -> vt100::Parser<History> {
        vt100::Parser::new_with_callbacks(
            2.try_into().unwrap(),
            12.try_into().unwrap(),
            0,
            History::new(12),
        )
    }

    #[test]
    fn packed_history_shares_styles_and_pins_wide_clusters() {
        let mut parser = parser();
        parser.process("\x1b[31;3m界e\u{0301}\r\nnext\r\nlive\r\nmore".as_bytes());
        let history = parser.callbacks();
        let line_pin = history.pin(Screen { line: 0, col: 1 }).unwrap();
        assert_eq!(line_pin.col, 0, "pin snaps to the start of a wide cell");
        let (_, page, first) = history.resolve(line_pin).unwrap();
        assert_eq!(size_of::<PackedCell>(), 8);
        assert_eq!(first.end - first.start, 2);
        assert_eq!(page.styles.entries.len(), 1);
        assert_eq!(page.styles.entries[0].references, 6);
        assert_eq!(history.page(1, 1).lines[0].text, "界e\u{0301}");
        assert_eq!(
            history.page(1, 1).lines[0].ansi,
            "\x1b[0;38;5;1;3m界e\u{0301}\x1b[0m"
        );

        parser.process(b"\r\nagain");
        assert!(parser.callbacks().resolve(line_pin).is_some());
        parser.process(&b"a\r\n".repeat(HISTORY_LINES + ROWS_PER_PAGE));
        let history = parser.callbacks();
        assert!(history.resolve(line_pin).is_none());
        assert_eq!(history.oldest_line() % ROWS_PER_PAGE as u64, 0);
        assert!(history.page(u64::MAX, usize::MAX).lines.len() <= PAGE_LINES);
        assert!(history.page(1, 1).truncated);
        assert!(history.bytes <= HISTORY_BYTES);
    }
}
