mod history;
mod input;
mod render_state;

use std::num::NonZeroU16;

use crate::PtySize;
use crate::vt::{DisplayMetrics, MouseProtocolEncoding, MouseProtocolMode, ScrollbackPage};

use self::history::{Formatter, History};
use self::input::Modes;
use self::render_state::{Active, RenderState, cursor, input_modes, row_cells};
use super::{
    BackendFrame, BackendUpdate, HISTORY_BYTES, HISTORY_LINES, PAGE_LINES, VtBackend,
    VtBackendError, VtInput, VtRenderDamage, VtRenderRow,
};

const SYNCHRONIZED_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

pub(super) struct RustBackend {
    parser: vt100::Parser<History>,
    inactive_main: Option<vt100::Screen>,
    render: RenderState,
    modes: Modes,
    held: Option<SynchronizedOutput>,
    sync_overflow: bool,
    responses: Vec<Vec<u8>>,
}

struct SynchronizedOutput {
    visible: String,
    bytes: usize,
}

impl RustBackend {
    pub(super) fn new(size: PtySize) -> Self {
        let (rows, cols) = dimensions(size);
        Self {
            parser: vt100::Parser::new_with_callbacks(rows, cols, 0, History::new(size.cols)),
            inactive_main: None,
            render: RenderState::new(size),
            modes: Modes::default(),
            held: None,
            sync_overflow: false,
            responses: Vec::new(),
        }
    }

    fn account_held(&mut self, count: usize) {
        if let Some(held) = self.held.as_mut() {
            held.bytes = held.bytes.saturating_add(count);
            self.sync_overflow |= held.bytes > SYNCHRONIZED_OUTPUT_BYTES;
        }
    }

    fn private_mode(&self, mode: u16) -> Option<bool> {
        let screen = self.parser.screen();
        match mode {
            1 => Some(screen.application_cursor()),
            9 => Some(screen.mouse_protocol_mode() == MouseProtocolMode::Press),
            25 => Some(!screen.hide_cursor()),
            47 | 1047 | 1049 => Some(screen.alternate_screen()),
            1000 => Some(screen.mouse_protocol_mode() == MouseProtocolMode::PressRelease),
            1002 => Some(screen.mouse_protocol_mode() == MouseProtocolMode::ButtonMotion),
            1003 => Some(screen.mouse_protocol_mode() == MouseProtocolMode::AnyMotion),
            1005 => Some(screen.mouse_protocol_encoding() == MouseProtocolEncoding::Utf8),
            1006 => Some(screen.mouse_protocol_encoding() == MouseProtocolEncoding::Sgr),
            2004 => Some(screen.bracketed_paste()),
            _ => self.modes.report(mode),
        }
    }

    fn track_text(&mut self, bytes: &[u8]) {
        if self.render.is_full() {
            self.parser.process(bytes);
            return;
        }
        let start = Active::from(self.cursor_position());
        let cols = self.parser.screen().size().1.get();
        self.parser.process(bytes);
        match bytes {
            b"\x1b=" | b"\x1b>" | b"\x1b7" | b"\x1b8" => return,
            [0x07..=0x09 | 0x0d] => return,
            _ => {}
        }
        let end = Active::from(self.cursor_position());
        if start.row == end.row
            && bytes.len() <= usize::from(cols.saturating_sub(start.col))
            && memchr::memchr3(b'\n', 0x0b, 0x0c, bytes).is_none()
            && bytes.first() != Some(&0x1b)
        {
            self.render.row(start);
        } else {
            // The active grid can scroll an interior DEC region without an
            // on_scroll callback. Refresh conservatively when text crosses rows.
            self.render.full();
        }
    }
}

impl VtBackend for RustBackend {
    fn write(&mut self, bytes: &[u8]) {
        self.account_held(bytes.len());
        self.track_text(bytes);
    }

    fn write_csi(&mut self, body: &[u8]) {
        self.account_held(body.len() + 2);
        let active = Active::from(self.cursor_position());
        match body {
            b"?1047h" => self.parser.process(b"\x1b[?47h"),
            b"?1047l" => {
                if self.alternate_screen() {
                    self.parser.process(b"\x1b[2J\x1b[?47l");
                }
            }
            _ => {
                self.parser.process(b"\x1b[");
                self.parser.process(body);
            }
        }
        match body.last() {
            Some(b'A'..=b'H' | b'`' | b'd' | b'f' | b'h' | b'l' | b'm' | b'q' | b'r' | b'u') => {}
            Some(b'@' | b'K' | b'P' | b'X') => self.render.row(active),
            _ => self.render.full(),
        }
    }

    fn write_query(&mut self, bytes: &[u8]) {
        let Some(mode) = bytes
            .strip_prefix(b"?")
            .and_then(|rest| rest.strip_suffix(b"$p"))
            .and_then(|digits| std::str::from_utf8(digits).ok()?.parse::<u16>().ok())
        else {
            return;
        };
        let status = self
            .private_mode(mode)
            .map_or(0, |enabled| if enabled { 1 } else { 2 });
        self.responses
            .push(format!("\x1b[?{mode};{status}$y").into_bytes());
    }

    fn before_mode(&mut self, mode: u16, enabled: bool) {
        let screen = self.parser.screen();
        if matches!(mode, 47 | 1047 | 1049) {
            if enabled && !screen.alternate_screen() {
                self.inactive_main = Some(screen.clone());
            } else if !enabled && screen.alternate_screen() {
                self.inactive_main = None;
            }
            self.render.full();
        }
        if mode == 2026 {
            match (enabled, self.modes.synchronized()) {
                (true, false) => {
                    self.held = Some(SynchronizedOutput {
                        visible: Formatter::visible(screen),
                        bytes: 0,
                    });
                }
                (false, true) => self.held = None,
                _ => {}
            }
        }
        self.modes.set(mode, enabled);
    }

    fn clear_scrollback(&mut self) {
        if !self.alternate_screen() {
            self.parser.callbacks_mut().clear();
        }
    }

    fn reset(&mut self) {
        self.inactive_main = None;
        self.parser.callbacks_mut().clear();
        self.render.full();
        self.modes = Modes::default();
        self.held = None;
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
        let (rows, cols) = dimensions(size);
        self.parser.set_size(rows, cols);
        self.parser.callbacks_mut().columns(size.cols);
        if let Some(inactive_main) = &mut self.inactive_main {
            inactive_main.set_size(rows, cols);
        }
        self.render = RenderState::new(size);
        Ok(())
    }

    fn cursor_position(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }

    fn alternate_screen(&self) -> bool {
        self.parser.screen().alternate_screen()
    }

    fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    fn can_snapshot(&self) -> bool {
        !self.modes.synchronized()
    }

    fn visible_text(&self) -> Result<String, VtBackendError> {
        Ok(self.held.as_ref().map_or_else(
            || Formatter::visible(self.parser.screen()),
            |previous| previous.visible.clone(),
        ))
    }

    fn frame(&self, size: PtySize) -> Result<BackendFrame, VtBackendError> {
        let screen = self.parser.screen();
        let cells = (0..size.rows)
            .flat_map(|row| row_cells(screen, size, row))
            .collect();
        let mut ansi = Formatter::ansi(screen, self.inactive_main.as_ref());
        self.modes.append_ansi(&mut ansi);
        Ok(BackendFrame {
            cells,
            wrapped_rows: (0..size.rows).map(|row| screen.row_wrapped(row)).collect(),
            cursor: cursor(screen, size),
            input_modes: input_modes(screen),
            ansi,
        })
    }

    fn render_update(&mut self, size: PtySize) -> Result<BackendUpdate, VtBackendError> {
        let screen = self.parser.screen();
        if self.modes.synchronized() {
            return Ok(BackendUpdate {
                damage: VtRenderDamage::None,
                rows: Vec::new(),
                cursor: cursor(screen, size),
                input_modes: input_modes(screen),
            });
        }
        Ok(self.render.update(screen, size))
    }

    fn history_tail(&self, limit: usize) -> Result<String, VtBackendError> {
        Ok(self.parser.callbacks().tail(limit))
    }

    fn fetch_scrollback(
        &self,
        before_line: u64,
        limit: usize,
    ) -> Result<ScrollbackPage, VtBackendError> {
        Ok(self.parser.callbacks().page(before_line, limit))
    }

    fn encode_input(
        &mut self,
        input: &[VtInput],
        size: PtySize,
        metrics: DisplayMetrics,
    ) -> Result<Vec<u8>, VtBackendError> {
        self.modes
            .encode(input, input_modes(self.parser.screen()), size, metrics)
    }
}

fn dimensions(size: PtySize) -> (NonZeroU16, NonZeroU16) {
    (
        NonZeroU16::new(size.rows).expect("validated rows"),
        NonZeroU16::new(size.cols).expect("validated columns"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vt::{
        IncompleteReason, KeyAction, KeyCode, KeyEvent, KeyModifiers, MouseAction, MouseButton,
        MouseEvent, Vt, VtBackendKind,
    };

    fn rust(size: PtySize) -> Vt {
        Vt::with_backend(size, VtBackendKind::Rust).unwrap()
    }

    #[test]
    fn synchronized_output_coalesces_dirty_rows_and_keeps_reads_stable() {
        let mut vt = rust(PtySize::default());
        let initial = vt.render_update().unwrap().unwrap();
        assert_eq!(initial.damage, VtRenderDamage::Full);
        assert_eq!(initial.rows.len(), 24);
        vt.feed(b"\x1b[?2026h\x1b[2;1Hfirst");
        assert!(vt.snapshot().is_none());
        assert!(vt.render_update().unwrap().is_none());
        assert_eq!(vt.read_screen(10).visible_text, "");
        assert_eq!(
            vt.read_screen(10).incomplete_reason,
            Some(IncompleteReason::Busy)
        );
        assert_eq!(vt.feed(b"\x1b[?2026$p").responses, [b"\x1b[?2026;1$y"]);
        vt.feed(b"\x1b[2;1Hlatest\x1b[3;1Hsecond");
        assert!(vt.render_update().unwrap().is_none());
        vt.feed(b"\x1b[?2026l");
        assert!(
            vt.snapshot().is_some(),
            "a snapshot must not consume damage"
        );
        let published = vt.render_update().unwrap().unwrap();
        assert_eq!(published.damage, VtRenderDamage::Rows);
        assert_eq!(
            published.rows.iter().map(|row| row.row).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(published.rows[0].cells[0].text, "l");
        assert!(vt.render_update().unwrap().is_none());
    }

    #[test]
    fn synchronized_output_rejects_a_batch_over_budget() {
        let mut backend = RustBackend::new(PtySize::default());
        backend.before_mode(2026, true);
        backend.account_held(SYNCHRONIZED_OUTPUT_BYTES);
        assert!(backend.flush().is_ok());
        backend.account_held(1);
        assert!(backend.flush().is_err());
    }

    #[test]
    fn formatter_unwraps_the_live_view_and_retained_history() {
        let mut vt = rust(PtySize { rows: 2, cols: 4 });
        vt.feed(b"abcdefg");
        assert_eq!(vt.read_screen(0).visible_text, "abcdefg");
        vt.feed(b"hij\r\nLAST\r\nEND");
        let screen = vt.read_screen(10);
        assert_eq!(screen.visible_text, "LAST\nEND");
        assert_eq!(screen.history_tail.as_deref(), Some("abcdefghij"));
        let snapshot = vt.snapshot().unwrap();
        let mut viewer = rust(snapshot.size);
        viewer.feed(&snapshot.ansi);
        assert_eq!(viewer.read_screen(0).visible_text, screen.visible_text);
    }

    #[test]
    fn typed_input_follows_terminal_modes() {
        let mut vt = rust(PtySize::default());
        let arrow = VtInput::Key(KeyEvent::press(KeyCode::Up));
        let ctrl_a = VtInput::Key(KeyEvent {
            code: KeyCode::Character('a'),
            action: KeyAction::Press,
            modifiers: KeyModifiers {
                control: true,
                ..Default::default()
            },
        });
        assert_eq!(vt.encode_input(&[arrow, ctrl_a]).unwrap(), b"\x1b[A\x01");
        vt.feed(b"\x1b[?1h\x1b[?67h");
        let backspace = VtInput::Key(KeyEvent::press(KeyCode::Backspace));
        assert_eq!(vt.encode_input(&[arrow, backspace]).unwrap(), b"\x1bOA\x08");
        vt.feed(b"\x1b[?1000;1006h");
        let press = MouseEvent {
            row: 4,
            col: 2,
            button: Some(MouseButton::Left),
            action: MouseAction::Press,
            modifiers: KeyModifiers::default(),
        };
        assert_eq!(
            vt.encode_input(&[VtInput::Mouse(press)]).unwrap(),
            b"\x1b[<0;3;5M"
        );
        let moving = MouseEvent {
            action: MouseAction::Motion,
            ..press
        };
        assert!(
            vt.encode_input(&[VtInput::Mouse(moving)])
                .unwrap()
                .is_empty()
        );
        vt.feed(b"\x1b[?1002;1016h");
        assert_eq!(
            vt.encode_input(&[VtInput::Mouse(moving)]).unwrap(),
            b"\x1b[<32;21;73M"
        );
        let snapshot = vt.snapshot().unwrap();
        let mut viewer = rust(snapshot.size);
        viewer.feed(&snapshot.ansi);
        assert_eq!(
            viewer
                .encode_input(&[backspace, VtInput::Mouse(moving)])
                .unwrap(),
            b"\x08\x1b[<32;21;73M"
        );
    }
}
