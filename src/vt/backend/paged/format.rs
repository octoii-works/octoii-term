use std::io::Write as _;

use crate::vt::{CursorStyle, ScrollbackLine, ScrollbackPage};

use super::PAGE_LINES;
use super::grid::Grid;
use super::pages::{PageList, RowView};
use super::style::Style;

fn append_plain(view: RowView<'_>, output: &mut String) {
    let from = output.len();
    for i in 0..view.used() {
        let cell = view.cell(i);
        if cell.continuation_cell() {
            continue;
        }
        if cell.has_text() {
            output.push_str(view.text(cell, &mut [0; 32]));
        } else {
            output.push(' ');
        }
    }
    if !view.wrapped() {
        output.truncate(from + output[from..].trim_end().len());
    }
}

pub(super) fn visible(grid: &Grid) -> String {
    let mut output = String::new();
    for row in 0..grid.rows() {
        let view = grid.source(row);
        let wrapped = view.wrapped();
        append_plain(view, &mut output);
        if !wrapped {
            output.push('\n');
        }
    }
    output.truncate(output.trim_end_matches('\n').len());
    output
}

pub(super) fn history_tail(pages: &PageList, limit: usize) -> String {
    let end = pages.history_end();
    let start = end.saturating_sub(limit as u64).max(pages.history_start());
    let mut output = String::new();
    for line in start..end {
        let Some(view) = pages
            .history(line)
            .and_then(|pin| pages.resolve(pin))
            .map(|loc| pages.source(loc))
        else {
            continue;
        };
        let wrapped = view.wrapped();
        append_plain(view, &mut output);
        if !wrapped && line + 1 < end {
            output.push('\n');
        }
    }
    output
}

pub(super) fn scrollback(pages: &PageList, before: u64, limit: usize) -> ScrollbackPage {
    let first = pages.history_start();
    let end = before.min(pages.history_end()).max(first);
    let start = end.saturating_sub(limit.min(PAGE_LINES) as u64).max(first);
    let lines = (start..end)
        .filter_map(|line| {
            let pin = pages.history(line)?;
            let row = pages.resolve(pin)?;
            let mut text = String::new();
            append_plain(pages.source(row), &mut text);
            let mut ansi = Vec::new();
            let mut style = Style::default();
            let view = pages.source(row);
            for col in 0..view.used() {
                let cell = view.cell(col);
                if cell.continuation_cell() {
                    continue;
                }
                let new_style = view.style(cell);
                if style != new_style {
                    new_style.format(&mut ansi);
                    style = new_style;
                }
                if cell.has_text() {
                    ansi.extend_from_slice(view.text(cell, &mut [0; 32]).as_bytes());
                } else {
                    ansi.push(b' ');
                }
            }
            if style != Style::default() {
                Style::default().format(&mut ansi);
            }
            Some(ScrollbackLine {
                line: pin.line,
                text,
                ansi: String::from_utf8(ansi).expect("UTF-8 capture"),
            })
        })
        .collect();
    ScrollbackPage {
        lines,
        next_before: (start > first && start < end).then_some(start),
        truncated: start == first && first != 0,
    }
}

pub(super) fn grid_ansi(grid: &Grid, output: &mut Vec<u8>) {
    output.extend_from_slice(b"\x1b[0m\x1b[?6l\x1b[r\x1b[H\x1b[2J");
    let mut last_style = Style::default();
    let mut pending_wrap = false;
    for row in 0..grid.rows() {
        let line = grid.source(row);
        let mut current_col = 0;
        let width = if line.wrapped() {
            line.width()
        } else {
            line.used()
        };
        for col in 0..width {
            let cell = line.cell(col);
            if cell.continuation_cell() {
                continue;
            }
            let style = line.style(cell);
            if !(cell.has_text() || line.wrapped() || pending_wrap || style != Style::default()) {
                continue;
            }
            if col != current_col || (!pending_wrap && current_col == 0) {
                write!(output, "\x1b[{};{}H", row + 1, col + 1).expect("Vec write");
            }
            pending_wrap = false;
            if style != last_style {
                style.format(output);
                last_style = style;
            }
            if cell.has_text() {
                output.extend_from_slice(line.text(cell, &mut [0; 32]).as_bytes());
            } else {
                output.push(b' ');
            }
            current_col = col + if cell.wide() { 2 } else { 1 };
        }
        if line.used() < line.width() {
            let fill = line.style(line.cell(line.width() - 1));
            if !line.wrapped() && fill != Style::default() {
                write!(output, "\x1b[{};{}H", row + 1, line.used() + 1).expect("Vec write");
                if fill != last_style {
                    fill.format(output);
                    last_style = fill;
                }
                output.extend_from_slice(b"\x1b[K");
            }
        }
        pending_wrap = line.wrapped();
    }
    if grid.region != (0..grid.rows()) {
        write!(
            output,
            "\x1b[{};{}r",
            grid.region.start + 1,
            grid.region.end
        )
        .expect("Vec write");
    }
    let row = if grid.origin {
        output.extend_from_slice(b"\x1b[?6h");
        grid.pos.row.saturating_sub(grid.region.start)
    } else {
        grid.pos.row
    };
    write!(
        output,
        "\x1b[{};{}H",
        row + 1,
        grid.pos.col.min(grid.cols - 1) + 1
    )
    .expect("Vec write");
}

pub(super) fn cursor_style(style: CursorStyle) -> u8 {
    match style {
        CursorStyle::Default => 0,
        CursorStyle::BlinkBlock => 1,
        CursorStyle::SteadyBlock => 2,
        CursorStyle::BlinkUnderline => 3,
        CursorStyle::SteadyUnderline => 4,
        CursorStyle::BlinkVerticalBar => 5,
        CursorStyle::SteadyVerticalBar => 6,
    }
}
