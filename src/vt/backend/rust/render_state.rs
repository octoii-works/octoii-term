use crate::PtySize;
use crate::vt::{InputModes, ScreenCell, ScreenCursor};

use super::{BackendUpdate, VtRenderDamage, VtRenderRow};

/// A coordinate in the parser's live grid. The cursor column may be one past
/// the right edge while an automatic wrap is pending.
#[derive(Clone, Copy)]
pub(super) struct Active {
    pub(super) row: u16,
    pub(super) col: u16,
}

impl From<(u16, u16)> for Active {
    fn from((row, col): (u16, u16)) -> Self {
        Self { row, col }
    }
}

/// A visible output cell. Converting from the active cursor clamps the wrap
/// position without changing the parser's position used in query replies.
struct Viewport {
    row: u16,
    col: u16,
}

impl Active {
    fn into_viewport(self, size: PtySize) -> Viewport {
        Viewport {
            row: self.row.min(size.rows - 1),
            col: self.col.min(size.cols - 1),
        }
    }
}

pub(super) struct RenderState {
    full: bool,
    rows: Vec<u64>,
}

impl RenderState {
    pub(super) fn new(size: PtySize) -> Self {
        Self {
            full: true,
            rows: vec![0; usize::from(size.rows).div_ceil(64)],
        }
    }

    pub(super) fn full(&mut self) {
        self.full = true;
    }

    pub(super) fn is_full(&self) -> bool {
        self.full
    }

    pub(super) fn row(&mut self, position: Active) {
        if !self.full {
            let row = usize::from(position.row);
            self.rows[row / 64] |= 1 << (row % 64);
        }
    }

    pub(super) fn update(&mut self, screen: &vt100::Screen, size: PtySize) -> BackendUpdate {
        let rows: Vec<_> = (0..size.rows)
            .filter(|row| {
                let row = usize::from(*row);
                self.full || self.rows[row / 64] & (1 << (row % 64)) != 0
            })
            .map(|row| VtRenderRow {
                row,
                wrapped: screen.row_wrapped(row),
                cells: row_cells(screen, size, row).collect(),
            })
            .collect();
        let damage = if self.full {
            VtRenderDamage::Full
        } else if rows.is_empty() {
            VtRenderDamage::None
        } else {
            VtRenderDamage::Rows
        };
        self.full = false;
        self.rows.fill(0);
        BackendUpdate {
            damage,
            rows,
            cursor: cursor(screen, size),
            input_modes: input_modes(screen),
        }
    }
}

pub(super) fn row_cells(
    screen: &vt100::Screen,
    size: PtySize,
    row: u16,
) -> impl Iterator<Item = ScreenCell> + '_ {
    (0..size.cols).map(move |col| copy_cell(screen.cell(row, col)))
}

pub(super) fn cursor(screen: &vt100::Screen, size: PtySize) -> ScreenCursor {
    let position = Active::from(screen.cursor_position()).into_viewport(size);
    ScreenCursor {
        row: position.row,
        col: position.col,
        visible: !screen.hide_cursor(),
        style: screen.cursor_style(),
    }
}

pub(super) fn input_modes(screen: &vt100::Screen) -> InputModes {
    InputModes {
        application_cursor: screen.application_cursor(),
        application_keypad: screen.application_keypad(),
        bracketed_paste: screen.bracketed_paste(),
        mouse_mode: screen.mouse_protocol_mode(),
        mouse_encoding: screen.mouse_protocol_encoding(),
    }
}

fn copy_cell(cell: Option<&vt100::Cell>) -> ScreenCell {
    ScreenCell {
        text: cell.map_or_else(String::new, |cell| cell.contents().to_owned()),
        wide: cell.is_some_and(vt100::Cell::is_wide),
        wide_continuation: cell.is_some_and(vt100::Cell::is_wide_continuation),
        foreground: cell.map_or(vt100::Color::Default, vt100::Cell::fgcolor),
        background: cell.map_or(vt100::Color::Default, vt100::Cell::bgcolor),
        bold: cell.is_some_and(vt100::Cell::bold),
        dim: cell.is_some_and(vt100::Cell::dim),
        italic: cell.is_some_and(vt100::Cell::italic),
        underline: cell.is_some_and(vt100::Cell::underline),
        inverse: cell.is_some_and(vt100::Cell::inverse),
    }
}
