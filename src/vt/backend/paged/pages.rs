use std::collections::{HashMap, VecDeque};
use std::mem::size_of;
use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

use crate::vt::ScreenCell;

use super::style::Style;
use super::{HISTORY_BYTES, HISTORY_LINES};

const CELLS_PER_PAGE: usize = 4096;
const ROWS_PER_PAGE: usize = 64;
const MAX_CLUSTER_BYTES: usize = 32;

/// An inline scalar or page-local UTF-8 cluster, a style ID, and width tags.
#[derive(Clone, Copy, Default)]
#[repr(C, align(8))]
pub(super) struct Cell(u64);

const _: () = {
    assert!(size_of::<Cell>() == 8);
    assert!(std::mem::align_of::<Cell>() == 8);
};

const WIDE: u64 = 1 << 56;
const CONT: u64 = 1 << 57;
const STYLE_MASK: u64 = 0xffff << 32;

impl Cell {
    const EMPTY: Self = Self(0);

    fn blank(style: u16) -> Self {
        Self(u64::from(style) << 32)
    }
    fn scalar(c: char, style: u16, wide: bool) -> Self {
        Self(u64::from(style) << 32 | u64::from(c) | if wide { WIDE } else { 0 })
    }
    fn continuation(style: u16) -> Self {
        Self(u64::from(style) << 32 | CONT)
    }
    pub(super) fn wide(self) -> bool {
        self.0 & WIDE != 0
    }
    pub(super) fn continuation_cell(self) -> bool {
        self.0 & CONT != 0
    }
    pub(super) fn has_text(self) -> bool {
        self.0 as u32 != 0 || self.cluster_len() != 0
    }
    fn style(self) -> u16 {
        (self.0 >> 32) as u16
    }
    fn cluster_len(self) -> usize {
        (self.0 >> 48) as u8 as usize
    }
    fn with_style(self, style: u16) -> Self {
        Self(self.0 & !STYLE_MASK | (u64::from(style) << 32))
    }
    fn with_cluster(self, offset: usize, len: usize) -> Self {
        Self(self.0 & !(0xff_u64 << 48 | u64::from(u32::MAX)) | (len as u64) << 48 | offset as u64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RowRef {
    page: usize,
    row: usize,
}

#[derive(Clone, Copy, Default)]
struct Row {
    used: usize,
    fill: u16,
    wrapped: bool,
    complex: bool,
    live: bool,
}

struct Page {
    id: u64,
    cols: usize,
    next: usize,
    live: usize,
    rows: Vec<Row>,
    cells: Vec<Cell>,
    styles: Vec<Style>,
    style_ids: HashMap<u64, u16>,
    last_style: u16,
    clusters: String,
    history: Option<(u64, usize)>,
}

impl Page {
    fn new(id: u64, cols: usize) -> Self {
        let mut result = Self {
            id,
            cols,
            next: 0,
            live: 0,
            rows: Vec::new(),
            cells: Vec::new(),
            styles: Vec::new(),
            style_ids: HashMap::new(),
            last_style: 0,
            clusters: String::new(),
            history: None,
        };
        result.reset(id, cols);
        result
    }

    fn reset(&mut self, id: u64, cols: usize) {
        self.id = id;
        self.cols = cols;
        self.next = 0;
        self.live = 0;
        let capacity = (CELLS_PER_PAGE / cols).clamp(1, ROWS_PER_PAGE);
        self.rows.resize(capacity, Row::default());
        self.cells.resize(capacity * cols, Cell::EMPTY);
        self.styles.clear();
        self.styles.push(Style::default());
        self.style_ids.clear();
        self.last_style = 0;
        self.clusters.clear();
        self.history = None;
    }

    fn style_id(&mut self, style: Style) -> u16 {
        if style == Style::default() {
            return 0;
        }
        if self.styles[usize::from(self.last_style)] == style {
            return self.last_style;
        }
        self.style_miss(style)
    }

    #[cold]
    #[inline(never)]
    fn style_miss(&mut self, style: Style) -> u16 {
        if self.styles.len() >= 2 * self.cells.len() + 64 {
            self.compact_styles();
        }
        let id = *self.style_ids.entry(style.key()).or_insert_with(|| {
            let id = self.styles.len() as u16;
            self.styles.push(style);
            id
        });
        self.last_style = id;
        id
    }

    fn compact_styles(&mut self) {
        let mut references = vec![0_u32; self.styles.len()];
        for (index, row) in self.rows.iter().enumerate().take(self.next) {
            if !row.live {
                continue;
            }
            references[usize::from(row.fill)] += 1;
            let start = index * self.cols;
            for cell in &self.cells[start..start + row.used] {
                references[usize::from(cell.style())] += 1;
            }
        }
        references[0] = 1;
        let mut ids = vec![0_u16; self.styles.len()];
        let mut next = 0;
        for (i, used) in references.into_iter().enumerate() {
            if used != 0 {
                ids[i] = next as u16;
                self.styles.swap(next, i);
                next += 1;
            }
        }
        self.styles.truncate(next);
        self.style_ids.clear();
        self.style_ids.extend(
            self.styles
                .iter()
                .enumerate()
                .skip(1)
                .map(|(i, style)| (style.key(), i as u16)),
        );
        self.last_style = 0;
        for (index, row) in self.rows.iter_mut().enumerate().take(self.next) {
            if !row.live {
                continue;
            }
            row.fill = ids[usize::from(row.fill)];
            let start = index * self.cols;
            for cell in &mut self.cells[start..start + row.used] {
                *cell = cell.with_style(ids[usize::from(cell.style())]);
            }
        }
    }

    fn compact_clusters(&mut self) {
        let mut new = String::new();
        for (i, row) in self.rows.iter().enumerate().take(self.next) {
            if !row.live {
                continue;
            }
            let start = i * self.cols;
            for cell in &mut self.cells[start..start + row.used] {
                let len = cell.cluster_len();
                if len != 0 {
                    let offset = cell.0 as u32 as usize;
                    let new_offset = new.len();
                    new.push_str(&self.clusters[offset..offset + len]);
                    *cell = cell.with_cluster(new_offset, len);
                }
            }
        }
        self.clusters = new;
    }

    fn row_mut(&mut self, i: usize) -> (&mut Row, &mut [Cell]) {
        let start = i * self.cols;
        (&mut self.rows[i], &mut self.cells[start..start + self.cols])
    }
}

pub(super) struct PageList {
    pages: Vec<Option<Page>>,
    unused: Vec<usize>,
    recycled: Option<Page>,
    tail: Option<usize>,
    next_id: u64,
    history: VecDeque<RowRef>,
    history_bytes: usize,
    next_line: u64,
}

impl PageList {
    pub(super) fn new() -> Self {
        Self {
            pages: Vec::new(),
            unused: Vec::new(),
            recycled: None,
            tail: None,
            next_id: 0,
            history: VecDeque::new(),
            history_bytes: 0,
            next_line: 0,
        }
    }

    fn page(&self, loc: RowRef) -> &Page {
        self.pages[loc.page].as_ref().expect("live page")
    }
    fn page_mut(&mut self, loc: RowRef) -> &mut Page {
        self.pages[loc.page].as_mut().expect("live page")
    }

    pub(super) fn new_row(&mut self, cols: usize, fill: Style) -> RowRef {
        let index = self
            .tail
            .filter(|&i| {
                let page = self.pages[i].as_ref().expect("live tail");
                page.cols == cols && page.next < page.rows.len()
            })
            .unwrap_or_else(|| {
                let id = self.next_id;
                self.next_id = id.checked_add(1).expect("page identity exhausted");
                let page = if let Some(mut page) = self.recycled.take() {
                    page.reset(id, cols);
                    page
                } else {
                    Page::new(id, cols)
                };
                let i = self.unused.pop().unwrap_or_else(|| {
                    self.pages.push(None);
                    self.pages.len() - 1
                });
                self.pages[i] = Some(page);
                self.tail = Some(i);
                i
            });
        let page = self.pages[index].as_mut().expect("live tail");
        let row = page.next;
        page.next += 1;
        page.live += 1;
        page.rows[row] = Row {
            fill: page.style_id(fill),
            live: true,
            ..Row::default()
        };
        RowRef { page: index, row }
    }

    pub(super) fn free(&mut self, loc: RowRef) {
        let page = self.page_mut(loc);
        debug_assert!(page.rows[loc.row].live);
        page.rows[loc.row].live = false;
        page.live -= 1;
        if page.live == 0 {
            if self.tail == Some(loc.page) {
                self.tail = None;
            }
            self.recycled = self.pages[loc.page].take();
            self.unused.push(loc.page);
        }
    }

    pub(super) fn record(&mut self, loc: RowRef) {
        let line = self.next_line;
        self.next_line = line.checked_add(1).expect("history identity exhausted");
        let page = self.page_mut(loc);
        let supplementary = page.clusters.capacity()
            + page.styles.capacity() * size_of::<Style>()
            + page.style_ids.capacity() * (size_of::<(u64, u16)>() + 1);
        let old = page
            .history
            .replace((line, supplementary))
            .map_or(0, |(_, bytes)| bytes);
        let cost = supplementary + row_cost(page.cols);
        self.history_bytes = self.history_bytes - old + cost;
        self.history.push_back(loc);
        while self.history_bytes > HISTORY_BYTES || self.history.len() > HISTORY_LINES {
            self.evict_page();
        }
    }

    #[cold]
    #[inline(never)]
    fn evict_page(&mut self) {
        let first = *self.history.front().expect("nonempty history");
        let (last, _) = self.page(first).history.expect("retained page");
        // A region edit can reorder active row handles. Reclaim every
        // retained row of this page and keep the visible history contiguous.
        while self.history_start() <= last {
            self.drop_history_row();
        }
    }

    fn drop_history_row(&mut self) {
        let line = self.history_start();
        let held = self.history.pop_front().expect("retained row");
        let page = self.page_mut(held);
        let (last, extras) = page.history.expect("retained page");
        let mut cost = row_cost(page.cols);
        if line == last {
            page.history = None;
            cost += extras;
        }
        self.history_bytes -= cost;
        self.free(held);
    }

    pub(super) fn clear_history(&mut self) {
        while !self.history.is_empty() {
            self.drop_history_row();
        }
    }

    pub(super) fn history_start(&self) -> u64 {
        self.next_line - self.history.len() as u64
    }
    pub(super) fn history_end(&self) -> u64 {
        self.next_line
    }

    pub(super) fn history(&self, line: u64) -> Option<Pin> {
        let loc = *self
            .history
            .get(usize::try_from(line.checked_sub(self.history_start())?).ok()?)?;
        Some(Pin {
            line,
            page_id: self.page(loc).id,
        })
    }

    pub(super) fn resolve(&self, pin: Pin) -> Option<RowRef> {
        let loc = *self
            .history
            .get(usize::try_from(pin.line.checked_sub(self.history_start())?).ok()?)?;
        (self.page(loc).id == pin.page_id).then_some(loc)
    }

    pub(super) fn clear_row(&mut self, loc: RowRef, style: Style) {
        let page = self.page_mut(loc);
        page.rows[loc.row] = Row {
            fill: page.style_id(style),
            live: true,
            ..Row::default()
        };
    }

    pub(super) fn set_wrapped(&mut self, loc: RowRef, wrapped: bool) {
        self.page_mut(loc).rows[loc.row].wrapped = wrapped;
    }

    pub(super) fn wrapped(&self, loc: RowRef) -> bool {
        self.page(loc).rows[loc.row].wrapped
    }
    pub(super) fn width(&self, loc: RowRef) -> usize {
        self.page(loc).cols
    }

    pub(super) fn ascii(&mut self, loc: RowRef, col: usize, bytes: &[u8], style: Style) {
        let page = self.page_mut(loc);
        let style = page.style_id(style);
        let (row, cells) = page.row_mut(loc.row);
        let end = col + bytes.len();
        materialize(row, cells, col);
        if row.complex {
            clear_glyph(row, cells, col);
            clear_glyph(row, cells, end - 1);
        }
        let header = u64::from(style) << 32;
        for (cell, &byte) in cells[col..end].iter_mut().zip(bytes) {
            *cell = Cell(header | u64::from(byte));
        }
        row.used = row.used.max(end);
    }

    pub(super) fn scalar(&mut self, loc: RowRef, col: usize, c: char, width: usize, style: Style) {
        let page = self.page_mut(loc);
        let style = page.style_id(style);
        let (row, cells) = page.row_mut(loc.row);
        materialize(row, cells, col);
        clear_glyph(row, cells, col);
        if width == 2 {
            clear_glyph(row, cells, col + 1);
            cells[col + 1] = Cell::continuation(style);
            row.complex = true;
        }
        cells[col] = Cell::scalar(c, style, width == 2);
        row.used = row.used.max(col + width);
    }

    pub(super) fn combine(&mut self, loc: RowRef, mut col: usize, c: char) {
        let page = self.page_mut(loc);
        let row = page.rows[loc.row];
        if col >= row.used {
            return;
        }
        let start = loc.row * page.cols;
        if page.cells[start + col].continuation_cell() {
            col = col.saturating_sub(1);
        }
        if !page.cells[start + col].has_text() {
            return;
        }
        if page.clusters.len() >= page.cells.len() * MAX_CLUSTER_BYTES * 2 {
            page.compact_clusters();
        }
        let cell = page.cells[start + col];
        let offset = page.clusters.len();
        let mut utf8 = [0; 4];
        let addition = c.encode_utf8(&mut utf8);
        let len = cell.cluster_len();
        if len == 0 {
            let base = char::from_u32(cell.0 as u32).expect("encoded scalar");
            page.clusters.push(base);
        } else {
            if len + addition.len() > MAX_CLUSTER_BYTES {
                return;
            }
            let old = cell.0 as u32 as usize;
            page.clusters.extend_from_within(old..old + len);
        }
        page.clusters.push_str(addition);
        page.cells[start + col] = cell.with_cluster(offset, page.clusters.len() - offset);
    }

    pub(super) fn erase(&mut self, loc: RowRef, range: Range<usize>, style: Style) {
        if range.is_empty() {
            return;
        }
        if range.start == 0 && range.end == self.width(loc) {
            self.clear_row(loc, style);
            return;
        }
        let page = self.page_mut(loc);
        let style = page.style_id(style);
        let (row, cells) = page.row_mut(loc.row);
        let end = if style == row.fill {
            range.end.min(row.used)
        } else {
            range.end
        };
        if range.start >= end {
            return;
        }
        materialize(row, cells, end);
        clear_glyph(row, cells, range.start);
        clear_glyph(row, cells, end - 1);
        cells[range.start..end].fill(Cell::blank(style));
        if range.end == cells.len() {
            row.wrapped = false;
        }
    }

    pub(super) fn move_cells(
        &mut self,
        loc: RowRef,
        col: usize,
        count: usize,
        insert: bool,
        style: Style,
    ) {
        let page = self.page_mut(loc);
        let style = page.style_id(style);
        let (row, cells) = page.row_mut(loc.row);
        let width = cells.len();
        let count = count.min(width.saturating_sub(col));
        if count == 0 {
            return;
        }
        materialize(row, cells, width);
        if cells[col].continuation_cell() {
            clear_glyph(row, cells, col);
        }
        let boundary = if insert { width - count } else { col + count };
        if boundary < width && cells[boundary].continuation_cell() {
            clear_glyph(row, cells, boundary);
        }
        if insert {
            cells.copy_within(col..width - count, col + count);
            cells[col..col + count].fill(Cell::blank(style));
        } else {
            cells.copy_within(col + count..width, col);
            cells[width - count..width].fill(Cell::blank(style));
        }
        row.wrapped = false;
    }

    pub(super) fn source(&self, loc: RowRef) -> RowView<'_> {
        let page = self.page(loc);
        let row = &page.rows[loc.row];
        let start = loc.row * page.cols;
        RowView {
            page,
            row,
            cells: &page.cells[start..start + row.used],
        }
    }

    #[cold]
    #[inline(never)]
    pub(super) fn join_grapheme(
        &mut self,
        loc: RowRef,
        mut col: usize,
        next: char,
    ) -> Option<isize> {
        let view = self.source(loc);
        if view.cell(col).continuation_cell() {
            col = col.saturating_sub(1);
        }
        let cell = view.cell(col);
        if !cell.has_text() {
            return None;
        }
        let mut scratch = [0; MAX_CLUSTER_BYTES];
        let text = view.text(cell, &mut scratch);
        let mut combined = [0; MAX_CLUSTER_BYTES + 4];
        combined[..text.len()].copy_from_slice(text.as_bytes());
        let encoded = next.len_utf8();
        let len = text.len() + encoded;
        next.encode_utf8(&mut combined[text.len()..len]);
        let combined = std::str::from_utf8(&combined[..len]).expect("stored UTF-8 and scalar");
        if combined.graphemes(true).nth(1).is_some() {
            return None;
        }
        if len > MAX_CLUSTER_BYTES {
            return Some(0);
        }
        let before = if cell.wide() { 2 } else { 1 };
        let available = (view.width() - col).min(2);
        let after = combined.width().max(1).min(available);
        self.combine(loc, col, next);
        if before != after {
            let page = self.page_mut(loc);
            let (row, cells) = page.row_mut(loc.row);
            let style = cells[col].style();
            if after == 2 {
                materialize(row, cells, col + 2);
                clear_glyph(row, cells, col + 1);
                cells[col].0 |= WIDE;
                cells[col + 1] = Cell::continuation(style);
                row.complex = true;
            } else {
                cells[col].0 &= !WIDE;
                cells[col + 1] = Cell::blank(row.fill);
            }
        }
        Some(after as isize - before as isize)
    }

    pub(super) fn reflow_width(&self, loc: RowRef, col: usize) -> usize {
        if self.source(loc).cell(col).wide() {
            2
        } else {
            1
        }
    }

    pub(super) fn transfer_cell(
        &mut self,
        source: RowRef,
        x: usize,
        target: RowRef,
        col: usize,
        width: usize,
    ) -> usize {
        let view = self.source(source);
        let cell = view.cell(x);
        let style = view.style(cell);
        if cell.continuation_cell() {
            return 1;
        }
        let advance = if cell.wide() { 2 } else { 1 };
        if cell.has_text() {
            let mut scratch = [0; MAX_CLUSTER_BYTES];
            let text = view.text(cell, &mut scratch);
            let len = text.len();
            let mut bytes = [0; MAX_CLUSTER_BYTES];
            bytes[..len].copy_from_slice(text.as_bytes());
            let mut chars = std::str::from_utf8(&bytes[..len])
                .expect("valid cell")
                .chars();
            self.scalar(
                target,
                col,
                chars.next().expect("text cell"),
                advance.min(width),
                style,
            );
            for c in chars {
                self.combine(target, col, c);
            }
        } else if style != Style::default() {
            self.erase(target, col..col + 1, style);
        }
        advance
    }

    pub(super) fn copy_row(&mut self, loc: RowRef, cols: usize, fill: Style) -> RowRef {
        let target = self.new_row(cols, fill);
        let width = cols.min(self.width(loc));
        let mut col = 0;
        while col < width {
            if self.reflow_width(loc, col) == 2 && col + 1 == width {
                break;
            }
            col += self.transfer_cell(loc, col, target, col, width);
        }
        self.set_wrapped(target, cols == self.width(loc) && self.wrapped(loc));
        target
    }
}

fn row_cost(cols: usize) -> usize {
    size_of::<RowRef>() + size_of::<Row>() + cols * size_of::<Cell>()
}

fn materialize(row: &mut Row, cells: &mut [Cell], end: usize) {
    if end > row.used {
        cells[row.used..end].fill(Cell::blank(row.fill));
        row.used = end;
    }
}

fn clear_glyph(row: &Row, cells: &mut [Cell], col: usize) {
    if col >= row.used {
        return;
    }
    let cell = cells[col];
    if cell.wide() {
        cells[col] = Cell::blank(cell.style());
        if col + 1 < row.used {
            cells[col + 1] = Cell::blank(cells[col + 1].style());
        }
    } else if cell.continuation_cell() && col > 0 {
        cells[col] = Cell::blank(cell.style());
        cells[col - 1] = Cell::blank(cells[col - 1].style());
    }
}

#[derive(Clone, Copy)]
pub(super) struct Pin {
    pub(super) line: u64,
    page_id: u64,
}

pub(super) struct RowView<'a> {
    page: &'a Page,
    row: &'a Row,
    cells: &'a [Cell],
}

impl RowView<'_> {
    pub(super) fn cell(&self, col: usize) -> Cell {
        self.cells
            .get(col)
            .copied()
            .unwrap_or_else(|| Cell::blank(self.row.fill))
    }
    pub(super) fn width(&self) -> usize {
        self.page.cols
    }
    pub(super) fn used(&self) -> usize {
        self.row.used
    }
    pub(super) fn wrapped(&self) -> bool {
        self.row.wrapped
    }
    pub(super) fn style(&self, cell: Cell) -> Style {
        self.page.styles[usize::from(cell.style())]
    }

    pub(super) fn text<'a>(
        &'a self,
        cell: Cell,
        scratch: &'a mut [u8; MAX_CLUSTER_BYTES],
    ) -> &'a str {
        let glyph = cell.0 as u32;
        let len = cell.cluster_len();
        if len != 0 {
            let start = glyph as usize;
            &self.page.clusters[start..start + len]
        } else if glyph == 0 {
            ""
        } else {
            char::from_u32(glyph)
                .expect("stored scalar")
                .encode_utf8(scratch)
        }
    }

    pub(super) fn screen_cell(&self, col: usize) -> ScreenCell {
        let cell = self.cell(col);
        let style = self.style(cell);
        ScreenCell {
            text: self.text(cell, &mut [0; MAX_CLUSTER_BYTES]).to_owned(),
            wide: cell.wide(),
            wide_continuation: cell.continuation_cell(),
            foreground: style.fg,
            background: style.bg,
            bold: style.bold(),
            dim: style.dim(),
            italic: style.italic(),
            underline: style.underline(),
            inverse: style.inverse(),
        }
    }
}
