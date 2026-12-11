#[cfg(feature = "ghostty-vt")]
use super::backend::ghostty::GhosttyBackend;
use super::backend::paged::PagedBackend;
use super::backend::{VtBackend, VtBackendError};
use super::framer::{Framer, Token};
use super::{
    DisplayMetrics, IncompleteReason, InputModes, ProgramState, ProgramStatus, ProgressState,
    ProgressUpdate, ScreenCursor, ScreenSnapshot, ScrollbackPage, ShellBoundary, TermEvent,
    TermMeta, TermNotification, UntrustedResumeHint, VtBackendKind, VtInput, VtRenderDamage,
    VtRenderUpdate, VtSnapshot, VtUpdate,
};
use crate::PtySize;

const STATUS_CHARS: usize = 256;
const NOTIFICATION_TITLE_CHARS: usize = 256;
const NOTIFICATION_BODY_CHARS: usize = 1024;

// One enum dispatch enters a monomorphized interpreter for an entire input chunk.
// The boxes own backend state for the lifetime of a terminal; there is no per-token vtable call.
pub(super) enum Renderer {
    Rust(Box<Interpreter<PagedBackend>>),
    #[cfg(feature = "ghostty-vt")]
    Ghostty(Box<Interpreter<GhosttyBackend>>),
}

macro_rules! dispatch_renderer {
    ($renderer:expr, $method:ident($($argument:expr),* $(,)?)) => {
        match $renderer {
            Renderer::Rust(interpreter) => interpreter.$method($($argument),*),
            #[cfg(feature = "ghostty-vt")]
            Renderer::Ghostty(interpreter) => interpreter.$method($($argument),*),
        }
    };
}

impl Renderer {
    pub(super) fn new(size: PtySize, kind: VtBackendKind) -> Result<Self, VtBackendError> {
        let metrics = DisplayMetrics::default();
        match kind {
            VtBackendKind::Rust => Ok(Self::Rust(Box::new(Interpreter::new(
                size,
                metrics,
                PagedBackend::new(size),
            )))),
            VtBackendKind::Ghostty => {
                #[cfg(feature = "ghostty-vt")]
                {
                    Ok(Self::Ghostty(Box::new(Interpreter::new(
                        size,
                        metrics,
                        GhosttyBackend::new(size, metrics)?,
                    ))))
                }
                #[cfg(not(feature = "ghostty-vt"))]
                {
                    Err(VtBackendError::Unavailable)
                }
            }
        }
    }

    pub(super) fn advance(
        &mut self,
        framer: &mut Framer,
        bytes: &[u8],
        output: Option<&mut VtUpdate>,
        observe: Option<&mut dyn FnMut(ProgramState, String) -> bool>,
        ground: Option<&mut Option<VtSnapshot>>,
    ) {
        dispatch_renderer!(self, advance(framer, bytes, output, observe, ground))
    }

    pub(super) fn settled_text(&self) -> Option<String> {
        dispatch_renderer!(self, settled_text())
    }

    pub(super) fn resize(&mut self, size: PtySize) {
        dispatch_renderer!(self, resize(size))
    }

    pub(super) fn set_metrics(&mut self, metrics: DisplayMetrics) {
        dispatch_renderer!(self, set_metrics(metrics))
    }

    pub(super) fn size(&self) -> PtySize {
        dispatch_renderer!(self, size())
    }

    pub(super) fn can_snapshot(&self) -> bool {
        dispatch_renderer!(self, can_snapshot())
    }

    pub(super) fn failed(&self) -> bool {
        dispatch_renderer!(self, failed())
    }

    pub(super) fn encode_input(&mut self, input: &[VtInput]) -> Result<Vec<u8>, VtBackendError> {
        dispatch_renderer!(self, encode_input(input))
    }

    pub(super) fn stream_offset(&self) -> u64 {
        dispatch_renderer!(self, stream_offset())
    }

    pub(super) fn meta(&self) -> &TermMeta {
        dispatch_renderer!(self, meta())
    }

    pub(super) fn bracketed_paste(&self) -> bool {
        dispatch_renderer!(self, bracketed_paste())
    }

    pub(super) fn clear_status(&mut self) -> Option<TermEvent> {
        dispatch_renderer!(self, clear_status())
    }

    pub(super) fn snapshot(&self) -> Result<VtSnapshot, VtBackendError> {
        dispatch_renderer!(self, snapshot())
    }

    pub(super) fn render_update(&mut self) -> Result<Option<VtRenderUpdate>, VtBackendError> {
        dispatch_renderer!(self, render_update())
    }

    pub(super) fn history_start(&self) -> Result<u64, VtBackendError> {
        dispatch_renderer!(self, history_start())
    }

    pub(super) fn restore_history_start(&mut self, start: u64) -> Result<(), VtBackendError> {
        dispatch_renderer!(self, restore_history_start(start))
    }

    pub(super) fn read_screen(
        &self,
        raw_offset: u64,
        reason: Option<IncompleteReason>,
        history_lines: usize,
    ) -> ScreenSnapshot {
        dispatch_renderer!(self, read_screen(raw_offset, reason, history_lines))
    }

    pub(super) fn fetch_scrollback(&self, before_line: u64, limit: usize) -> ScrollbackPage {
        dispatch_renderer!(self, fetch_scrollback(before_line, limit))
    }
}

pub(super) struct Interpreter<B> {
    backend: B,
    size: PtySize,
    meta: TermMeta,
    metrics: DisplayMetrics,
    stream_offset: u64,
    alternate_screen: bool,
    failed: bool,
    conceal_seen: bool,
    rendered: Option<RenderState>,
    view: [GridView; 2],
}

#[derive(Eq, PartialEq)]
struct RenderState {
    size: PtySize,
    alternate_screen: bool,
    cursor: ScreenCursor,
    input_modes: InputModes,
    metrics: DisplayMetrics,
}

#[derive(Clone, Copy, Default)]
struct GridView {
    scroll_top: u16,
    origin: bool,
    saved_origin: bool,
}

impl<B: VtBackend> Interpreter<B> {
    fn new(size: PtySize, metrics: DisplayMetrics, backend: B) -> Self {
        Self {
            backend,
            size,
            meta: TermMeta::default(),
            metrics,
            stream_offset: 0,
            alternate_screen: false,
            failed: false,
            conceal_seen: false,
            rendered: None,
            view: [GridView::default(); 2],
        }
    }

    fn advance(
        &mut self,
        framer: &mut Framer,
        bytes: &[u8],
        mut output: Option<&mut VtUpdate>,
        mut observe: Option<&mut dyn FnMut(ProgramState, String) -> bool>,
        mut ground: Option<&mut Option<VtSnapshot>>,
    ) {
        framer.advance(bytes, |token| {
            if let Some(callback) = observe.as_mut()
                && let Token::Osc(body) = token
                && let Some(state) = settled_status(body)
            {
                self.flush(output.as_deref_mut());
                if let Some(text) = self.settled_text()
                    && !callback(state, text)
                {
                    observe = None;
                }
            }
            // A socket read may contain both the synchronized-output reset and
            // the next frame's start. An attaching viewer needs the boundary
            // between them even when the read itself finishes mid-frame.
            let boundary = ground.is_some() && matches!(token, Token::Csi(body)
                if body.strip_prefix(b"?").and_then(|body| body.strip_suffix(b"l"))
                    .is_some_and(|params| params.split(|byte| *byte == b';').any(|mode| decimal(mode) == Some(2026))));
            self.consume(token, output.as_deref_mut());
            if boundary {
                self.flush(output.as_deref_mut());
                if self.can_snapshot() && let Ok(snapshot) = self.snapshot()
                    && let Some(slot) = ground.take()
                {
                    *slot = Some(snapshot);
                }
            }
        });
        self.flush(output);
    }

    fn settled_text(&self) -> Option<String> {
        if self.conceal_seen || !self.can_snapshot() {
            return None;
        }
        self.backend.visible_text().ok()
    }

    pub(super) fn resize(&mut self, size: PtySize) {
        self.size = size;
        self.failed |= self.backend.resize(size, self.metrics).is_err();
        for view in &mut self.view {
            view.scroll_top = view.scroll_top.min(size.rows.saturating_sub(2));
        }
    }

    pub(super) fn set_metrics(&mut self, metrics: DisplayMetrics) {
        self.metrics = metrics;
        self.failed |= self.backend.set_metrics(self.size, metrics).is_err();
    }

    pub(super) fn size(&self) -> PtySize {
        self.size
    }

    pub(super) fn can_snapshot(&self) -> bool {
        !self.failed && self.backend.can_snapshot()
    }

    pub(super) fn failed(&self) -> bool {
        self.failed
    }

    pub(super) fn flush(&mut self, output: Option<&mut VtUpdate>) {
        match self.backend.flush() {
            Ok(responses) => {
                if let Some(output) = output {
                    output.responses.extend(responses);
                }
            }
            Err(_) => self.failed = true,
        }
    }

    pub(super) fn encode_input(&mut self, input: &[VtInput]) -> Result<Vec<u8>, VtBackendError> {
        self.backend.encode_input(input, self.size, self.metrics)
    }

    pub(super) fn stream_offset(&self) -> u64 {
        self.stream_offset
    }

    pub(super) fn meta(&self) -> &TermMeta {
        &self.meta
    }

    pub(super) fn bracketed_paste(&self) -> bool {
        self.backend.bracketed_paste()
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
        self.backend.write(bytes);
        self.publish_display(bytes, output);
    }

    fn publish_display(&mut self, bytes: &[u8], output: Option<&mut VtUpdate>) {
        self.stream_offset = self
            .stream_offset
            .checked_add(bytes.len() as u64)
            .expect("terminal stream offset exhausted");
        if let Some(output) = output {
            output.filtered.extend_from_slice(bytes);
        }
    }

    fn escape(&mut self, body: &[u8], mut output: Option<&mut VtUpdate>) {
        match body {
            b"Z" => self.answer(output, b"\x1b[?1;2c".to_vec()),
            b"=" | b">" | b"M" | b"7" | b"8" | b"c" => {
                if body[0] == b'c' {
                    self.backend.reset();
                }
                self.display(&[b'\x1b', body[0]], output.as_deref_mut());
                let view = &mut self.view[usize::from(self.alternate_screen)];
                match body {
                    b"7" => view.saved_origin = view.origin,
                    b"8" => view.origin = view.saved_origin,
                    b"c" => {
                        self.alternate_screen = false;
                        self.view = [GridView::default(); 2];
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

    fn csi(&mut self, body: &[u8], mut output: Option<&mut VtUpdate>) {
        let Some((&command, params)) = body.split_last() else {
            return;
        };
        match command {
            b'c' if absent_or_zero(params) => self.answer(output, b"\x1b[?1;2c".to_vec()),
            b'c' if params.strip_prefix(b">").is_some_and(absent_or_zero) => {
                self.answer(output, b"\x1b[>0;1;0c".to_vec());
            }
            b'n' => {
                self.flush(output.as_deref_mut());
                if let Some(response) = self.status_report(params) {
                    reply(output, response);
                }
            }
            b't' if decimal(params) == Some(16) => {
                let metrics = self.metrics;
                self.answer(
                    output,
                    format!(
                        "\x1b[6;{};{}t",
                        metrics.cell_height_px, metrics.cell_width_px
                    )
                    .into_bytes(),
                );
            }
            // Queries handled by a capable backend stay off the Viewer stream.
            b'u' if params == b"?" => self.authority_csi(body, output),
            b'p' if params.strip_suffix(b"$").is_some_and(|query| {
                is_numeric_params(query.strip_prefix(b"?").unwrap_or(query))
            }) =>
            {
                self.authority_csi(body, output)
            }
            b'u' if is_numeric_params(params)
                || params.split_first().is_some_and(|(prefix, rest)| {
                    matches!(*prefix, b'>' | b'<' | b'=') && is_numeric_params(rest)
                }) =>
            {
                self.display_csi(body, output)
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
                if !self.alternate_screen {
                    self.backend.clear_scrollback();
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
                // The plain-text backend formatter can include concealed cells.
                self.conceal_seen |= params.split(|byte| *byte == b';').any(|param| {
                    decimal(param.split(|byte| *byte == b':').next().unwrap_or_default()) == Some(8)
                });
                self.display_csi(body, output);
            }
            _ => {}
        }
    }

    fn display_csi(&mut self, body: &[u8], mut output: Option<&mut VtUpdate>) {
        self.backend.write_csi(body);
        self.publish_display(b"\x1b[", output.as_deref_mut());
        self.publish_display(body, output);
    }

    fn authority_csi(&mut self, body: &[u8], output: Option<&mut VtUpdate>) {
        self.backend.write_query(b"\x1b[");
        self.backend.write_query(body);
        self.flush(output);
    }

    fn answer(&mut self, mut output: Option<&mut VtUpdate>, response: Vec<u8>) {
        self.flush(output.as_deref_mut());
        reply(output, response);
    }

    fn set_modes(&mut self, params: &[u8], command: u8, mut output: Option<&mut VtUpdate>) {
        for param in params.split(|byte| *byte == b';') {
            let Some(mode) = decimal(param) else {
                continue;
            };
            if !matches!(
                mode,
                1 | 6
                    | 9
                    | 25
                    | 47
                    | 67
                    | 1000
                    | 1002
                    | 1003
                    | 1005
                    | 1006
                    | 1016
                    | 1047
                    | 1049
                    | 2004
                    | 2026
                    | 2027
            ) {
                continue;
            }
            let index = usize::from(self.alternate_screen);
            self.backend.before_mode(mode, command == b'h');
            if mode == 6 {
                self.view[index].origin = command == b'h';
            }
            if matches!(mode, 47 | 1047 | 1049) && command == b'h' && index == 0 {
                self.alternate_screen = true;
                if mode == 1049 {
                    self.view[0].saved_origin = self.view[0].origin;
                }
            } else if matches!(mode, 47 | 1047 | 1049) && command == b'l' && index == 1 {
                self.alternate_screen = false;
                if mode == 1049 {
                    self.view[0].origin = self.view[0].saved_origin;
                }
            }
            if mode == 1049 && command == b'h' {
                self.view[1] = GridView::default();
            }
            let prefix = param.iter().take_while(|byte| **byte == b'0').count();
            let digits = &param[prefix..];
            let mut body = [0; 6];
            body[0] = b'?';
            let final_byte = 1 + digits.len();
            body[1..final_byte].copy_from_slice(digits);
            body[final_byte] = command;
            self.display_csi(&body[..=final_byte], output.as_deref_mut());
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
        let view = &mut self.view[usize::from(self.alternate_screen)];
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
                let (row, col) = self.backend.cursor_position();
                let view = self.view[usize::from(self.backend.alternate_screen())];
                let base = if view.origin { view.scroll_top } else { 0 };
                let row = row.saturating_sub(base) + 1;
                let col = col.saturating_add(1).min(self.size().cols);
                Some(format!("\x1b[{private}{row};{col}R").into_bytes())
            }
            _ => None,
        }
    }

    #[cold]
    #[inline(never)]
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
            Some(8 | 22 | 66) => {
                if body.iter().all(|&b| b >= 0x20 && b != 0x7f) {
                    let mut frame = Vec::with_capacity(body.len() + 4);
                    frame.extend_from_slice(b"\x1b]");
                    frame.extend_from_slice(body);
                    frame.extend_from_slice(b"\x1b\\");
                    self.display(&frame, output);
                }
                return;
            }
            Some(9) if value == b"4" || value.starts_with(b"4;") => {
                let Some(progress) = value.strip_prefix(b"4;").and_then(progress_update) else {
                    return;
                };
                self.meta.progress = (progress.state != ProgressState::Clear).then_some(progress);
                TermEvent::Progress(progress)
            }
            Some(9 | 99 | 133 | 633 | 777 | 3008 | 7900 | 7901) if output.is_none() => return,
            Some(9) => {
                let Some(event) = notification(None, value) else {
                    return;
                };
                event
            }
            Some(number @ 10..=12) => {
                self.dynamic_colors(number, value, output.as_deref_mut());
                return;
            }
            Some(133) => {
                let Some(boundary) = shell_boundary(value) else {
                    return;
                };
                TermEvent::ShellBoundary(boundary)
            }
            Some(code @ (99 | 633 | 3008 | 7900 | 7901)) => TermEvent::Osc {
                code,
                payload: value.to_vec(),
            },
            Some(777) => {
                let Some((title, body)) = value.strip_prefix(b"notify;").and_then(split_parameter)
                else {
                    return;
                };
                let Some(event) = notification(Some(title), body) else {
                    return;
                };
                event
            }
            Some(7501) => {
                if let Some(event) = self.program_status(value) {
                    event
                } else if output.is_some() && value.contains(&b'=') {
                    TermEvent::Osc {
                        code: 7501,
                        payload: value.to_vec(),
                    }
                } else {
                    return;
                }
            }
            Some(7577) => {
                if value.windows(4).any(|w| w == b"mac=") || value.starts_with(b"v=") {
                    if output.is_none() {
                        return;
                    }
                    TermEvent::Osc {
                        code: 7577,
                        payload: value.to_vec(),
                    }
                } else {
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
                10 => self.metrics.foreground,
                11 => self.metrics.background,
                12 => self.metrics.cursor,
                _ => break,
            };
            if setting == b"?" {
                let [red, green, blue] = color.map(|channel| u16::from(channel) * 257);
                self.answer(
                    output.as_deref_mut(),
                    format!("\x1b]{number};rgb:{red:04x}/{green:04x}/{blue:04x}\x1b\\")
                        .into_bytes(),
                );
            } else if let Some(requested) = parse_color(setting) {
                match number {
                    10 => self.metrics.foreground = requested,
                    11 => self.metrics.background = requested,
                    12 => self.metrics.cursor = requested,
                    _ => unreachable!(),
                }
                self.failed |= self.backend.set_metrics(self.size, self.metrics).is_err();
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

    pub(super) fn snapshot(&self) -> Result<VtSnapshot, VtBackendError> {
        let frame = self.backend.frame(self.size)?;
        Ok(VtSnapshot {
            size: self.size,
            stream_offset: self.stream_offset,
            alt_screen: self.backend.alternate_screen(),
            cells: frame.cells,
            wrapped_rows: frame.wrapped_rows,
            cursor: frame.cursor,
            input_modes: frame.input_modes,
            display_metrics: self.metrics,
            ansi: frame.ansi,
        })
    }

    pub(super) fn render_update(&mut self) -> Result<Option<VtRenderUpdate>, VtBackendError> {
        let frame = self.backend.render_update(self.size)?;
        let state = RenderState {
            size: self.size,
            alternate_screen: self.backend.alternate_screen(),
            cursor: frame.cursor,
            input_modes: frame.input_modes,
            metrics: self.metrics,
        };
        if frame.damage == VtRenderDamage::None && self.rendered.as_ref() == Some(&state) {
            return Ok(None);
        }
        self.rendered = Some(state);
        Ok(Some(VtRenderUpdate {
            size: self.size,
            stream_offset: self.stream_offset,
            alt_screen: self.backend.alternate_screen(),
            damage: frame.damage,
            rows: frame.rows,
            cursor: frame.cursor,
            input_modes: frame.input_modes,
            display_metrics: self.metrics,
        }))
    }

    pub(super) fn history_start(&self) -> Result<u64, VtBackendError> {
        self.backend.history_start()
    }

    pub(super) fn restore_history_start(&mut self, start: u64) -> Result<(), VtBackendError> {
        self.backend.restore_history_start(start)
    }

    pub(super) fn read_screen(
        &self,
        raw_offset: u64,
        reason: Option<IncompleteReason>,
        history_lines: usize,
    ) -> ScreenSnapshot {
        let PtySize { cols, rows } = self.size;
        let alt_screen = self.backend.alternate_screen();
        let busy = self.meta.status.as_ref().is_some_and(|status| {
            matches!(
                status.state,
                ProgramState::Working | ProgramState::Blocked | ProgramState::Error
            )
        }) || !self.backend.can_snapshot();
        let mut incomplete_reason = reason.or(if alt_screen {
            Some(IncompleteReason::AltScreen)
        } else if busy {
            Some(IncompleteReason::Busy)
        } else {
            None
        });
        let visible_text = self.backend.visible_text().unwrap_or_else(|_| {
            incomplete_reason = Some(IncompleteReason::ScreenGap);
            String::new()
        });
        let history_tail = if incomplete_reason.is_none() && history_lines > 0 {
            match self.backend.history_tail(history_lines) {
                Ok(history) => Some(history),
                Err(_) => {
                    incomplete_reason = Some(IncompleteReason::ScreenGap);
                    None
                }
            }
        } else {
            None
        };
        ScreenSnapshot {
            cols,
            rows,
            alt_screen,
            raw_offset,
            visible_text,
            history_tail,
            incomplete_reason,
        }
    }

    pub(super) fn fetch_scrollback(&self, before_line: u64, limit: usize) -> ScrollbackPage {
        self.backend
            .fetch_scrollback(before_line, limit)
            .unwrap_or(ScrollbackPage {
                lines: Vec::new(),
                next_before: None,
                truncated: true,
            })
    }
}

fn settled_status(body: &[u8]) -> Option<ProgramState> {
    let mut fields = body.splitn(3, |byte| *byte == b';');
    if decimal(fields.next()?) != Some(7501) {
        return None;
    }
    match fields.next()? {
        b"blocked" => Some(ProgramState::Blocked),
        b"done" => Some(ProgramState::Done),
        b"error" => Some(ProgramState::Error),
        _ => None,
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

fn split_parameter(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let separator = memchr::memchr(b';', bytes)?;
    Some((&bytes[..separator], &bytes[separator + 1..]))
}

fn progress_update(value: &[u8]) -> Option<ProgressUpdate> {
    let (state, percentage) = split_parameter(value)
        .map_or((value, None), |(state, percentage)| {
            (state, Some(percentage))
        });
    let state = match state {
        b"0" => ProgressState::Clear,
        b"1" => ProgressState::Normal,
        b"2" => ProgressState::Error,
        b"3" => ProgressState::Indeterminate,
        b"4" => ProgressState::Paused,
        _ => return None,
    };
    let progress = match percentage {
        Some(bytes) => Some(u8::try_from(decimal(bytes)?).ok().filter(|n| *n <= 100)?),
        None => None,
    };
    Some(ProgressUpdate { state, progress })
}

fn notification(title: Option<&[u8]>, body: &[u8]) -> Option<TermEvent> {
    let title = title.map(|bytes| plain_text(bytes, NOTIFICATION_TITLE_CHARS));
    let body = plain_text(body, NOTIFICATION_BODY_CHARS);
    if body.is_empty() && title.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    Some(TermEvent::Notification(TermNotification { title, body }))
}

fn shell_boundary(value: &[u8]) -> Option<ShellBoundary> {
    Some(match value {
        b"A" => ShellBoundary::PromptStart,
        b"B" => ShellBoundary::CommandStart,
        b"C" => ShellBoundary::CommandExecuted,
        b"D" => ShellBoundary::CommandFinished { exit_code: None },
        _ => {
            let code = value.strip_prefix(b"D;")?;
            let digits = code.strip_prefix(b"-").unwrap_or(code);
            if !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let exit_code = str::from_utf8(code).ok()?.parse().ok()?;
            ShellBoundary::CommandFinished {
                exit_code: Some(exit_code),
            }
        }
    })
}

fn plain_text(bytes: &[u8], max_chars: usize) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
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
