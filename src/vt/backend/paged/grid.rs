use std::collections::VecDeque;
use std::ops::Range;

use crate::PtySize;

use super::pages::{PageList, RowRef, RowView};
use super::style::Style;

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub(super) struct Active {
    pub(super) row: usize,
    /// Equal to the number of columns when an automatic wrap is pending.
    pub(super) col: usize,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Saved {
    pos: Active,
    style: Style,
    origin: bool,
}

pub(super) struct Grid {
    pub(super) pages: PageList,
    view: VecDeque<RowRef>,
    pub(super) pos: Active,
    pub(super) cols: usize,
    pub(super) origin: bool,
    pub(super) region: Range<usize>,
    pub(super) damage: Damage,
    saved: Saved,
    retain_history: bool,
}

impl Grid {
    pub(super) fn new(size: PtySize, retain_history: bool) -> Self {
        let mut pages = PageList::new();
        let cols = usize::from(size.cols);
        let rows = usize::from(size.rows);
        let view = (0..rows)
            .map(|_| pages.new_row(cols, Style::default()))
            .collect();
        Self {
            pages,
            view,
            pos: Active::default(),
            cols,
            origin: false,
            region: 0..rows,
            damage: Damage::new(rows),
            saved: Saved::default(),
            retain_history,
        }
    }

    pub(super) fn rows(&self) -> usize {
        self.view.len()
    }
    pub(super) fn source(&self, row: usize) -> RowView<'_> {
        self.pages.source(self.view[row])
    }

    pub(super) fn save(&mut self, style: Style) {
        self.saved = Saved {
            pos: self.pos,
            style,
            origin: self.origin,
        };
    }

    pub(super) fn restore(&mut self) -> Style {
        self.pos = Active {
            row: self.saved.pos.row.min(self.rows() - 1),
            col: self.saved.pos.col.min(self.cols),
        };
        self.origin = self.saved.origin;
        self.saved.style
    }

    pub(super) fn reset(&mut self, fill: Style) {
        self.erase_rows(0..self.rows(), fill);
        self.pos = Active::default();
        self.saved = Saved::default();
        self.origin = false;
        self.region = 0..self.rows();
    }

    pub(super) fn place(&mut self, row: usize, col: usize) {
        self.row_absolute(row);
        self.pos.col = col.min(self.cols - 1);
    }

    pub(super) fn row_absolute(&mut self, row: usize) {
        self.pos.row = if self.origin {
            (self.region.start + row).min(self.region.end - 1)
        } else {
            row.min(self.rows() - 1)
        };
        self.pos.col = self.pos.col.min(self.cols - 1);
    }

    pub(super) fn delta_row(&mut self, delta: isize) {
        let bounds = if self.region.contains(&self.pos.row) {
            self.region.clone()
        } else {
            0..self.rows()
        };
        self.pos.row = self
            .pos
            .row
            .saturating_add_signed(delta)
            .clamp(bounds.start, bounds.end - 1);
        self.pos.col = self.pos.col.min(self.cols - 1);
    }

    pub(super) fn delta_col(&mut self, delta: isize) {
        self.pos.col = self.pos.col.saturating_add_signed(delta).min(self.cols - 1);
    }

    pub(super) fn set_region(&mut self, top: usize, bottom: usize) {
        let bottom = bottom.min(self.rows());
        self.region = if top + 1 < bottom {
            top..bottom
        } else {
            0..self.rows()
        };
        self.place(0, 0);
    }

    #[inline]
    pub(super) fn ascii(&mut self, mut bytes: &[u8], style: Style) {
        while !bytes.is_empty() {
            if self.pos.col == self.cols {
                self.wrap();
            }
            let count = bytes.len().min(self.cols - self.pos.col);
            let row = self.pos.row;
            self.pages
                .ascii(self.view[row], self.pos.col, &bytes[..count], style);
            self.damage.row(row);
            self.pos.col += count;
            bytes = &bytes[count..];
        }
    }

    pub(super) fn scalar(&mut self, c: char, mut width: usize, style: Style) {
        if width == 0 {
            let (row, col) = if self.pos.col != 0 {
                (self.pos.row, self.pos.col - 1)
            } else if self.pos.row != 0 && self.pages.wrapped(self.view[self.pos.row - 1]) {
                (self.pos.row - 1, self.cols - 1)
            } else {
                return;
            };
            self.pages.combine(self.view[row], col, c);
            self.damage.row(row);
            return;
        }
        if width > self.cols {
            width = 1;
        }
        if self.pos.col + width > self.cols {
            self.wrap();
        }
        self.pages
            .scalar(self.view[self.pos.row], self.pos.col, c, width, style);
        self.damage.row(self.pos.row);
        self.pos.col += width;
    }

    pub(super) fn join_cluster(&mut self, c: char) -> bool {
        let Some(col) = self.pos.col.checked_sub(1) else {
            return false;
        };
        let loc = self.view[self.pos.row];
        let Some(width_delta) = self.pages.join_grapheme(loc, col, c) else {
            return false;
        };
        self.pos.col = self
            .pos
            .col
            .saturating_add_signed(width_delta)
            .min(self.cols);
        self.damage.row(self.pos.row);
        true
    }

    #[cold]
    #[inline(never)]
    fn wrap(&mut self) {
        self.pages.set_wrapped(self.view[self.pos.row], true);
        self.damage.row(self.pos.row);
        self.pos.col = 0;
        self.line_feed(Style::default());
    }

    #[inline]
    pub(super) fn line_feed(&mut self, fill: Style) {
        self.pos.col = self.pos.col.min(self.cols - 1);
        if self.pos.row + 1 == self.region.end {
            self.scroll_up(self.region.start, 1, fill);
        } else {
            self.pos.row = (self.pos.row + 1).min(self.rows() - 1);
        }
    }

    pub(super) fn reverse_index(&mut self, fill: Style) {
        self.pos.col = self.pos.col.min(self.cols - 1);
        if self.pos.row == self.region.start {
            self.scroll_down(self.region.start, 1, fill);
        } else {
            self.pos.row = self.pos.row.saturating_sub(1);
        }
    }

    pub(super) fn scroll_up(&mut self, top: usize, count: usize, fill: Style) {
        let bottom = self.region.end;
        let count = count.min(bottom.saturating_sub(top));
        if count == 0 {
            return;
        }
        let history = self.retain_history && top == 0 && bottom == self.rows();
        if history {
            for _ in 0..count {
                let old = self.view.pop_front().expect("active row");
                self.pages.record(old);
                self.view.push_back(self.pages.new_row(self.cols, fill));
            }
        } else {
            for _ in 0..count {
                let old = self.view.remove(top).expect("scroll region row");
                self.pages.clear_row(old, fill);
                self.view.insert(bottom - 1, old);
            }
        }
        self.damage.range(top..bottom);
    }

    pub(super) fn scroll_down(&mut self, top: usize, count: usize, fill: Style) {
        let bottom = self.region.end;
        let count = count.min(bottom.saturating_sub(top));
        if count == 0 {
            return;
        }
        for _ in 0..count {
            let old = self.view.remove(bottom - 1).expect("scroll region row");
            self.pages.clear_row(old, fill);
            self.view.insert(top, old);
        }
        self.damage.range(top..bottom);
    }

    pub(super) fn cursor_erase(&mut self, range: Range<usize>, fill: Style) {
        self.pages.erase(self.view[self.pos.row], range, fill);
        self.damage.row(self.pos.row);
    }

    pub(super) fn erase_rows(&mut self, rows: Range<usize>, fill: Style) {
        for i in rows.clone() {
            self.pages.clear_row(self.view[i], fill);
        }
        self.damage.range(rows);
    }

    pub(super) fn move_cells(&mut self, count: usize, insert: bool, fill: Style) {
        self.pages
            .move_cells(self.view[self.pos.row], self.pos.col, count, insert, fill);
        self.damage.row(self.pos.row);
    }

    #[cold]
    #[inline(never)]
    pub(super) fn resize(&mut self, size: PtySize) {
        let rows = usize::from(size.rows);
        let cols = usize::from(size.cols);
        let old_rows = self.rows();
        if cols != self.cols {
            if self.retain_history {
                self.reflow(cols);
            } else {
                for slot in &mut self.view {
                    let old = *slot;
                    *slot = self.pages.copy_row(old, cols, Style::default());
                    self.pages.free(old);
                }
                self.pos.col = self.pos.col.min(cols - 1);
            }
            self.cols = cols;
        }
        while self.rows() > rows && self.pos.row + 1 < self.rows() {
            let old = self.view.pop_back().expect("active row");
            self.pages.free(old);
        }
        while self.rows() > rows {
            let old = self.view.pop_front().expect("active row");
            if self.retain_history {
                self.pages.record(old);
            } else {
                self.pages.free(old);
            }
            self.pos.row -= 1;
        }
        while self.rows() < rows {
            self.view
                .push_back(self.pages.new_row(cols, Style::default()));
        }
        if self.region == (0..old_rows) || self.region.start + 1 >= rows {
            self.region = 0..rows;
        } else {
            self.region.end = self.region.end.min(rows);
        }
        self.damage = Damage::new(rows);
    }

    fn reflow(&mut self, cols: usize) {
        let old = std::mem::take(&mut self.view);
        let cursor = self.pos;
        let mut row = self.pages.new_row(cols, Style::default());
        let mut col = 0;
        for (old_index, old_row) in old.into_iter().enumerate() {
            let wrapped = self.pages.wrapped(old_row);
            let used = self.pages.source(old_row).used();
            let limit = used.max(if old_index == cursor.row {
                cursor.col
            } else {
                0
            });
            let mut x = 0;
            while x < limit {
                let width = self.pages.reflow_width(old_row, x).min(cols);
                if col + width > cols {
                    self.pages.set_wrapped(row, true);
                    self.view.push_back(row);
                    row = self.pages.new_row(cols, Style::default());
                    col = 0;
                }
                if old_index == cursor.row && (x..x + width).contains(&cursor.col) {
                    self.pos = Active {
                        row: self.view.len(),
                        col: col + cursor.col - x,
                    };
                }
                x += self.pages.transfer_cell(old_row, x, row, col, cols);
                col += width;
            }
            if old_index == cursor.row && cursor.col == limit {
                self.pos = Active {
                    row: self.view.len(),
                    col,
                };
            }
            if !wrapped {
                self.view.push_back(row);
                row = self.pages.new_row(cols, Style::default());
                col = 0;
            }
            self.pages.free(old_row);
        }
        if col != 0 {
            self.view.push_back(row);
        } else {
            self.pages.free(row);
        }
    }
}

pub(super) struct Damage {
    pub(super) full: bool,
    bits: Vec<u64>,
}

impl Damage {
    fn new(rows: usize) -> Self {
        Self {
            full: true,
            bits: vec![0; rows.div_ceil(64)],
        }
    }
    pub(super) fn row(&mut self, row: usize) {
        if !self.full {
            self.bits[row / 64] |= 1 << (row % 64);
        }
    }
    fn range(&mut self, rows: Range<usize>) {
        if self.full {
            return;
        }
        if rows.start == 0 && rows.end >= self.bits.len() * 64 {
            self.full = true;
        } else {
            for row in rows {
                self.row(row);
            }
        }
    }
    pub(super) fn contains(&self, row: usize) -> bool {
        self.full || self.bits[row / 64] & (1 << (row % 64)) != 0
    }
    pub(super) fn clear(&mut self) {
        self.full = false;
        self.bits.fill(0);
    }
}
