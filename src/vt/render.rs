use std::collections::VecDeque;
use std::num::NonZeroU16;

use super::framer::Token;
use super::{
    DisplayMetrics, IncompleteReason, InputModes, ProgramState, ProgramStatus, ScreenCell,
    ScreenCursor, ScreenSnapshot, ScrollbackLine, ScrollbackPage, TermEvent, TermMeta,
    UntrustedResumeHint, VtSnapshot, VtUpdate,
};
use crate::PtySize;

const HISTORY_LINES: usize = 8192;
const HISTORY_BYTES: usize = 4 * 1024 * 1024;
const PAGE_LINES: usize = 512;
const STATUS_CHARS: usize = 256;

pub(super) struct Renderer {
    parser: vt100::Parser<History>,
    meta: TermMeta,
    metrics: DisplayMetrics,
    stream_offset: u64,
    /// The main screen's visual state immediately before entering the alternate screen.
    inactive_main: Option<vt100::Screen>,
    view: [GridView; 2],
}

#[derive(Clone, Copy, Default)]
struct GridView {
    scroll_top: u16,
    origin: bool,
    saved_origin: bool,
}

#[derive(Default)]
struct History {
    next_line: u64,
    bytes: usize,
    lines: VecDeque<ScrollbackLine>,
}

impl History {
    fn clear(&mut self) {
        self.lines.clear();
        self.bytes = 0;
    }

    fn page(&self, before_line: u64, limit: usize) -> ScrollbackPage {
        let end = self.lines.partition_point(|line| line.line < before_line);
        let start = end.saturating_sub(limit.min(PAGE_LINES));
        let lines = self.lines.range(start..end).cloned().collect();
        ScrollbackPage {
            next_before: (start != 0 && start < end).then(|| self.lines[start].line),
            lines,
            truncated: start == 0
                && self.lines.front().map_or(self.next_line, |line| line.line) != 0,
        }
    }
}

impl vt100::Callbacks for History {
    fn on_scroll(&mut self, contents: vt100::capture::RowContents<'_>, alternate_screen: bool) {
        if alternate_screen {
            return;
        }
        let mut ansi = String::new();
        contents
            .write_formatted_basic(&mut ansi, &mut Default::default())
            .expect("writing a String cannot fail");
        let plain = vt100::capture::basic_formatted_to_plain(&ansi).collect::<String>();
        let text = plain.trim_end().to_owned();
        self.bytes += ansi.len() + text.len();
        self.lines.push_back(ScrollbackLine {
            line: self.next_line,
            text,
            ansi,
        });
        self.next_line = self
            .next_line
            .checked_add(1)
            .expect("scrollback ID exhausted");
        while self.lines.len() > HISTORY_LINES || self.bytes > HISTORY_BYTES {
            let line = self.lines.pop_front().expect("nonempty scrollback");
            self.bytes -= line.ansi.len() + line.text.len();
        }
    }
}

impl Renderer {
    pub(super) fn new(size: PtySize) -> Self {
        let (rows, cols) = dimensions(size);
        Self {
            // The callback owns one bounded history ring with stable line IDs.
            parser: vt100::Parser::new_with_callbacks(rows, cols, 0, History::default()),
            meta: TermMeta::default(),
            metrics: DisplayMetrics::default(),
            stream_offset: 0,
            inactive_main: None,
            view: [GridView::default(); 2],
        }
    }

    pub(super) fn resize(&mut self, size: PtySize) {
        let (rows, cols) = dimensions(size);
        self.parser.set_size(rows, cols);
        if let Some(inactive_main) = &mut self.inactive_main {
            inactive_main.set_size(rows, cols);
        }
        for view in &mut self.view {
            view.scroll_top = view.scroll_top.min(size.rows.saturating_sub(2));
        }
    }

    pub(super) fn set_metrics(&mut self, metrics: DisplayMetrics) {
        self.metrics = metrics;
    }

    pub(super) fn size(&self) -> PtySize {
        let (rows, cols) = self.parser.screen().size();
        PtySize {
            rows: rows.get(),
            cols: cols.get(),
        }
    }

    pub(super) fn stream_offset(&self) -> u64 {
        self.stream_offset
    }

    pub(super) fn meta(&self) -> &TermMeta {
        &self.meta
    }

    pub(super) fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    pub(super) fn clear_status(&mut self) -> Option<TermEvent> {
        self.meta
            .status
            .take()
            .map(|_| TermEvent::StatusChanged(None))
    }

    pub(super) fn consume(&mut self, token: Token<'_>, output: Option<&mut VtUpdate>) {
        match token {
            Token::Text(bytes) => self.display(bytes, output),
            Token::Escape(body) => self.escape(body, output),
            Token::Csi(body) => self.csi(body, output),
            Token::Osc(body) => self.osc(body, output),
        }
    }

    fn display(&mut self, bytes: &[u8], output: Option<&mut VtUpdate>) {
        self.parser.process(bytes);
        self.stream_offset = self
            .stream_offset
            .checked_add(bytes.len() as u64)
            .expect("terminal stream offset exhausted");
        if let Some(output) = output {
            output.filtered.extend_from_slice(bytes);
        }
    }

    fn escape(&mut self, body: &[u8], output: Option<&mut VtUpdate>) {
        match body {
            b"Z" => reply(output, b"\x1b[?1;2c".to_vec()),
            b"=" | b">" | b"M" | b"7" | b"8" | b"c" => {
                self.display(&[b'\x1b', body[0]], output);
                let view = &mut self.view[usize::from(self.parser.screen().alternate_screen())];
                match body {
                    b"7" => view.saved_origin = view.origin,
                    b"8" => view.origin = view.saved_origin,
                    b"c" => {
                        self.inactive_main = None;
                        self.view = [GridView::default(); 2];
                        self.parser.callbacks_mut().clear();
                    }
                    _ => {}
                }
            }
            // DEC Index and Next Line use the same model operations as LF and CR.
            b"D" => self.display(b"\n", output),
            b"E" => self.display(b"\r\n", output),
            _ => {}
        }
    }

    fn csi(&mut self, body: &[u8], output: Option<&mut VtUpdate>) {
        let Some((&command, params)) = body.split_last() else {
            return;
        };
        match command {
            b'c' if absent_or_zero(params) => reply(output, b"\x1b[?1;2c".to_vec()),
            b'c' if params.strip_prefix(b">").is_some_and(absent_or_zero) => {
                reply(output, b"\x1b[>0;1;0c".to_vec());
            }
            b'n' => {
                if let Some(response) = self.status_report(params) {
                    reply(output, response);
                }
            }
            b't' if decimal(params) == Some(16) => {
                let metrics = self.metrics;
                reply(
                    output,
                    format!(
                        "\x1b[6;{};{}t",
                        metrics.cell_height_px, metrics.cell_width_px
                    )
                    .into_bytes(),
                );
            }
            b'h' | b'l' if params.starts_with(b"?") => {
                self.set_modes(&params[1..], command, output);
            }
            b'q' if params.strip_suffix(b" ").is_some_and(|param| {
                param.is_empty() || decimal(param).is_some_and(|value| value <= 6)
            }) =>
            {
                self.display_csi(body, output)
            }
            b'J' | b'K' if params.strip_prefix(b"?").is_some_and(is_numeric_params) => {
                self.display_csi(body, output);
            }
            b'J' if decimal(params) == Some(3) => {
                if !self.parser.screen().alternate_screen() {
                    self.parser.callbacks_mut().clear();
                }
                self.display_csi(body, output);
            }
            b'r' if is_numeric_params(params) => {
                self.set_scroll_region(params);
                self.display_csi(body, output);
            }
            b'@'
            | b'A'..=b'H'
            | b'J'..=b'M'
            | b'P'
            | b'S'
            | b'T'
            | b'X'
            | b'`'
            | b'b'
            | b'd'
            | b'f'
                if is_numeric_params(params) =>
            {
                // XTerm's multi-parameter CSI T reports mouse tracking. A single
                // parameter is the display-only scroll-down command.
                if command != b'T' || !params.contains(&b';') {
                    self.display_csi(body, output);
                }
            }
            b'm' if params
                .iter()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b';' | b':')) =>
            {
                self.display_csi(body, output);
            }
            _ => {}
        }
    }

    fn display_csi(&mut self, body: &[u8], output: Option<&mut VtUpdate>) {
        let mut sequence = Vec::with_capacity(2 + body.len());
        sequence.extend_from_slice(b"\x1b[");
        sequence.extend_from_slice(body);
        self.display(&sequence, output);
    }

    fn set_modes(&mut self, params: &[u8], command: u8, mut output: Option<&mut VtUpdate>) {
        for param in params.split(|byte| *byte == b';') {
            let Some(mode) = decimal(param) else {
                continue;
            };
            if !matches!(
                mode,
                1 | 6 | 9 | 25 | 47 | 1000 | 1002 | 1003 | 1005 | 1006 | 1049 | 2004
            ) {
                continue;
            }
            let screen = self.parser.screen();
            let index = usize::from(screen.alternate_screen());
            if mode == 6 {
                self.view[index].origin = command == b'h';
            }
            if matches!(mode, 47 | 1049) && command == b'h' && index == 0 {
                self.inactive_main = Some(screen.clone());
                if mode == 1049 {
                    self.view[0].saved_origin = self.view[0].origin;
                }
            } else if matches!(mode, 47 | 1049) && command == b'l' && index == 1 {
                self.inactive_main = None;
                if mode == 1049 {
                    self.view[0].origin = self.view[0].saved_origin;
                }
            }
            if mode == 1049 && command == b'h' {
                self.view[1] = GridView::default();
            }
            let sequence = format!("\x1b[?{mode}{}", char::from(command));
            self.display(sequence.as_bytes(), output.as_deref_mut());
        }
    }

    fn set_scroll_region(&mut self, params: &[u8]) {
        let mut fields = params.split(|byte| *byte == b';');
        let top = fields.next().and_then(decimal).unwrap_or(1).max(1);
        let rows = self.size().rows;
        let bottom = fields
            .next()
            .and_then(decimal)
            .filter(|value| *value != 0)
            .unwrap_or(rows);
        let view = &mut self.view[usize::from(self.parser.screen().alternate_screen())];
        view.scroll_top = if top < bottom.min(rows) { top - 1 } else { 0 };
    }

    fn status_report(&self, params: &[u8]) -> Option<Vec<u8>> {
        let (private, number) = match params.strip_prefix(b"?") {
            Some(number) => ("?", number),
            None => ("", params),
        };
        match decimal(number) {
            Some(5) if private.is_empty() => Some(b"\x1b[0n".to_vec()),
            Some(6) => {
                let screen = self.parser.screen();
                let (row, col) = screen.cursor_position();
                let view = self.view[usize::from(screen.alternate_screen())];
                let base = if view.origin { view.scroll_top } else { 0 };
                let row = row.saturating_sub(base) + 1;
                let col = col.saturating_add(1).min(self.size().cols);
                Some(format!("\x1b[{private}{row};{col}R").into_bytes())
            }
            _ => None,
        }
    }

    fn osc(&mut self, body: &[u8], mut output: Option<&mut VtUpdate>) {
        let mut fields = body.splitn(2, |byte| *byte == b';');
        let number = fields.next().unwrap_or_default();
        let value = fields.next().unwrap_or_default();
        let event = match decimal(number) {
            Some(0 | 2) => {
                let title = plain_text(value, 1024);
                self.meta.title = Some(title.clone());
                TermEvent::TitleChanged(title)
            }
            Some(7) => {
                let cwd = plain_text(value, 4096);
                self.meta.cwd_hint = Some(cwd.clone());
                TermEvent::CwdChanged(cwd)
            }
            Some(number @ 10..=12) => {
                self.dynamic_colors(number, value, output.as_deref_mut());
                return;
            }
            Some(7501) => {
                let Some(event) = self.program_status(value) else {
                    return;
                };
                event
            }
            Some(7577) => {
                let hint = plain_text(value, 4096);
                let (command, cwd) = hint
                    .rsplit_once(';')
                    .map_or((hint.as_str(), None), |(command, cwd)| {
                        (command, (!cwd.is_empty()).then(|| cwd.to_owned()))
                    });
                if command.is_empty() {
                    return;
                }
                let hint = UntrustedResumeHint {
                    command_line: command.to_owned(),
                    cwd,
                };
                self.meta.resume_hint = Some(hint.clone());
                TermEvent::ResumeHintChanged(hint)
            }
            // OSC is handled inside the authority. In particular no clipboard
            // sequence, passthrough payload, or query is sent to a Viewer.
            _ => return,
        };
        if let Some(output) = output {
            output.events.push(event);
        }
    }

    fn dynamic_colors(&mut self, mut number: u16, value: &[u8], mut output: Option<&mut VtUpdate>) {
        for setting in value.split(|byte| *byte == b';') {
            let color = match number {
                10 => &mut self.metrics.foreground,
                11 => &mut self.metrics.background,
                12 => &mut self.metrics.cursor,
                _ => break,
            };
            if setting == b"?" {
                let [red, green, blue] = color.map(|channel| u16::from(channel) * 257);
                reply(
                    output.as_deref_mut(),
                    format!("\x1b]{number};rgb:{red:04x}/{green:04x}/{blue:04x}\x1b\\")
                        .into_bytes(),
                );
            } else if let Some(requested) = parse_color(setting) {
                *color = requested;
            }
            number += 1;
        }
    }

    fn program_status(&mut self, value: &[u8]) -> Option<TermEvent> {
        let mut fields = value.splitn(2, |byte| *byte == b';');
        let state = match fields.next()? {
            b"working" => ProgramState::Working,
            b"blocked" => ProgramState::Blocked,
            b"idle" => ProgramState::Idle,
            b"done" => ProgramState::Done,
            b"error" => ProgramState::Error,
            b"clear" => return self.clear_status(),
            _ => return None,
        };
        let message = plain_text(fields.next().unwrap_or_default(), STATUS_CHARS);
        let next = Some(ProgramStatus { state, message });
        if self.meta.status == next {
            return None;
        }
        self.meta.status.clone_from(&next);
        Some(TermEvent::StatusChanged(next))
    }

    pub(super) fn snapshot(&self) -> VtSnapshot {
        let screen = self.parser.screen();
        let size = self.size();
        let (row, col) = screen.cursor_position();
        let cells = (0..size.rows)
            .flat_map(|row| (0..size.cols).map(move |col| to_cell(screen.cell(row, col))))
            .collect();
        let mut ansi = Vec::new();
        if let Some(inactive_main) = &self.inactive_main {
            ansi.extend_from_slice(inactive_main.state_formatted().as_bytes());
            ansi.extend_from_slice(b"\x1b[?1049h");
        }
        ansi.extend_from_slice(screen.state_formatted().as_bytes());
        VtSnapshot {
            size,
            stream_offset: self.stream_offset,
            alt_screen: screen.alternate_screen(),
            cells,
            wrapped_rows: (0..size.rows).map(|row| screen.row_wrapped(row)).collect(),
            cursor: ScreenCursor {
                row,
                col: col.min(size.cols - 1),
                visible: !screen.hide_cursor(),
                style: screen.cursor_style(),
            },
            input_modes: InputModes {
                application_cursor: screen.application_cursor(),
                application_keypad: screen.application_keypad(),
                bracketed_paste: screen.bracketed_paste(),
                mouse_mode: screen.mouse_protocol_mode(),
                mouse_encoding: screen.mouse_protocol_encoding(),
            },
            display_metrics: self.metrics,
            ansi,
        }
    }

    pub(super) fn read_screen(
        &self,
        raw_offset: u64,
        reason: Option<IncompleteReason>,
        history_lines: usize,
    ) -> ScreenSnapshot {
        let screen = self.parser.screen();
        let PtySize { cols, rows } = self.size();
        let alt_screen = screen.alternate_screen();
        let busy = self.meta.status.as_ref().is_some_and(|status| {
            matches!(
                status.state,
                ProgramState::Working | ProgramState::Blocked | ProgramState::Error
            )
        });
        let incomplete_reason = reason.or(if alt_screen {
            Some(IncompleteReason::AltScreen)
        } else if busy {
            Some(IncompleteReason::Busy)
        } else {
            None
        });
        let visible_text = screen
            .rows(0, cols)
            .map(|row| row.trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let history_tail = (incomplete_reason.is_none() && history_lines > 0).then(|| {
            let lines = &self.parser.callbacks().lines;
            lines
                .iter()
                .skip(lines.len().saturating_sub(history_lines))
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        });
        ScreenSnapshot {
            cols,
            rows,
            alt_screen,
            raw_offset,
            visible_text: visible_text.trim_end_matches('\n').to_owned(),
            history_tail,
            incomplete_reason,
        }
    }

    pub(super) fn fetch_scrollback(&self, before_line: u64, limit: usize) -> ScrollbackPage {
        self.parser.callbacks().page(before_line, limit)
    }
}

fn dimensions(size: PtySize) -> (NonZeroU16, NonZeroU16) {
    (
        NonZeroU16::new(size.rows).expect("validated rows"),
        NonZeroU16::new(size.cols).expect("validated columns"),
    )
}

fn to_cell(cell: Option<&vt100::Cell>) -> ScreenCell {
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

fn is_numeric_params(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|byte| byte.is_ascii_digit() || *byte == b';')
}

fn absent_or_zero(bytes: &[u8]) -> bool {
    bytes.is_empty() || decimal(bytes) == Some(0)
}

fn decimal(bytes: &[u8]) -> Option<u16> {
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    str::from_utf8(bytes).ok()?.parse().ok()
}

fn plain_text(bytes: &[u8], max_chars: usize) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max_chars)
        .collect()
}

fn reply(output: Option<&mut VtUpdate>, response: Vec<u8>) {
    if let Some(output) = output {
        output.responses.push(response);
    }
}

fn parse_color(bytes: &[u8]) -> Option<[u8; 3]> {
    if let Some(rgb) = bytes.strip_prefix(b"rgb:") {
        let mut channels = rgb.split(|byte| *byte == b'/');
        let result = [
            color_channel(channels.next()?)?,
            color_channel(channels.next()?)?,
            color_channel(channels.next()?)?,
        ];
        return channels.next().is_none().then_some(result);
    }
    let rgb = bytes.strip_prefix(b"#")?;
    if !matches!(rgb.len(), 3 | 6 | 9 | 12) {
        return None;
    }
    let width = rgb.len() / 3;
    Some([
        color_channel(&rgb[..width])?,
        color_channel(&rgb[width..2 * width])?,
        color_channel(&rgb[2 * width..])?,
    ])
}

fn color_channel(bytes: &[u8]) -> Option<u8> {
    if !(1..=4).contains(&bytes.len()) || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let value = u32::from_str_radix(str::from_utf8(bytes).ok()?, 16).ok()?;
    let max = (1 << (4 * bytes.len())) - 1;
    Some(((value * 255 + max / 2) / max) as u8)
}
