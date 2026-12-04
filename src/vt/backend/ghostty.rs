//! Thread confinement for the safe libghostty-vt binding's !Send handles.

use std::collections::BTreeMap;
use std::sync::{
    LazyLock,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::thread;

use ghostty_vt::{
    Error, Event, RenderState, Terminal, TerminalOptions, fmt, key, mouse, render, screen,
    selection, snapshot, style, terminal,
};
use terminal::{Mode, Point, PointCoordinate, PointSpace};

use crate::PtySize;
use crate::vt::{
    Color, CursorStyle, DisplayMetrics, InputModes, MouseProtocolEncoding, MouseProtocolMode,
    ScreenCell, ScreenCursor, ScrollbackLine, ScrollbackPage,
};

use super::{
    BackendFrame, BackendUpdate, HISTORY_BYTES, HISTORY_LINES, KeyAction, KeyCode, KeyEvent,
    KeyModifiers, MouseAction, MouseButton, MouseEvent, PAGE_LINES, VtBackend, VtBackendError,
    VtInput, VtRenderDamage, VtRenderRow,
};

type Registry = BTreeMap<usize, NativeTerminal>;
type Work = Box<dyn FnOnce(&mut Registry) + Send>;

static WORKERS: LazyLock<Result<Vec<mpsc::SyncSender<Work>>, String>> = LazyLock::new(|| {
    let count = thread::available_parallelism().map_or(1, |count| count.get().min(4));
    (0..count)
        .map(|index| {
            let (sender, receiver) = mpsc::sync_channel::<Work>(64);
            thread::Builder::new()
                .name(format!("octoii-vt-{index}"))
                .spawn(move || {
                    let mut registry = Registry::new();
                    while let Ok(work) = receiver.recv() {
                        work(&mut registry);
                    }
                })
                .map_err(|error| error.to_string())?;
            Ok(sender)
        })
        .collect()
});
static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

pub(in crate::vt) struct GhosttyBackend {
    id: usize,
    worker: mpsc::SyncSender<Work>,
    pending: Vec<u8>,
    state: TerminalState,
    history_breaks: Vec<usize>,
}

impl GhosttyBackend {
    pub(in crate::vt) fn new(
        size: PtySize,
        metrics: DisplayMetrics,
    ) -> Result<Self, VtBackendError> {
        let workers = WORKERS
            .as_ref()
            .map_err(|error| VtBackendError::Native(error.clone()))?;
        let id = NEXT_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| VtBackendError::WorkerStopped)?;
        let worker = workers[id % workers.len()].clone();
        let mut handle = Self {
            id,
            worker,
            pending: Vec::new(),
            state: TerminalState::default(),
            history_breaks: Vec::new(),
        };
        handle.state = handle.request(move |registry| {
            let native = NativeTerminal::new(size, metrics).map_err(native_error)?;
            let state = native.state().map_err(native_error)?;
            registry.insert(id, native);
            Ok(state)
        })?;
        Ok(handle)
    }

    fn request<R: Send + 'static>(
        &self,
        execute: impl FnOnce(&mut Registry) -> Result<R, VtBackendError> + Send + 'static,
    ) -> Result<R, VtBackendError> {
        let (reply, result) = mpsc::sync_channel(1);
        self.worker
            .send(Box::new(move |registry| {
                let _ = reply.send(execute(registry));
            }))
            .map_err(|_| VtBackendError::WorkerStopped)?;
        result.recv().map_err(|_| VtBackendError::WorkerStopped)?
    }

    fn call<R: Send + 'static>(
        &self,
        execute: impl FnOnce(&mut NativeTerminal) -> Result<R, Error> + Send + 'static,
    ) -> Result<R, VtBackendError> {
        let id = self.id;
        self.request(move |registry| {
            let terminal = registry.get_mut(&id).ok_or(VtBackendError::WorkerStopped)?;
            execute(terminal).map_err(native_error)
        })
    }
}

impl Drop for GhosttyBackend {
    fn drop(&mut self) {
        let id = self.id;
        let _ = self.worker.send(Box::new(move |registry| {
            registry.remove(&id);
        }));
    }
}

impl VtBackend for GhosttyBackend {
    fn write(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    fn write_query(&mut self, bytes: &[u8]) {
        self.write(bytes);
    }

    fn clear_scrollback(&mut self) {
        self.history_breaks.push(self.pending.len());
    }

    fn reset(&mut self) {
        self.history_breaks.push(self.pending.len());
    }

    fn flush(&mut self) -> Result<Vec<Vec<u8>>, VtBackendError> {
        if self.pending.is_empty() {
            return Ok(Vec::new());
        }
        let mut bytes = std::mem::take(&mut self.pending);
        let mut breaks = std::mem::take(&mut self.history_breaks);
        let (pending, breaks, state, responses) = self.call(move |native| {
            let mut start = 0;
            for end in breaks.drain(..) {
                native.terminal.vt_write(&bytes[start..end]);
                native.history.refresh(&native.terminal)?;
                native.history.invalidate()?;
                start = end;
            }
            native.terminal.vt_write(&bytes[start..]);
            bytes.clear();
            if native.terminal.has_vt_processing_error()? {
                return Err(Error::InvalidValue);
            }
            Ok((bytes, breaks, native.state()?, native.responses()))
        })?;
        self.pending = pending;
        self.history_breaks = breaks;
        self.state = state;
        Ok(responses)
    }

    fn resize(&mut self, size: PtySize, metrics: DisplayMetrics) -> Result<(), VtBackendError> {
        self.state = self.call(move |native| {
            native.history.refresh(&native.terminal)?;
            native.history.invalidate()?;
            native.terminal.resize(
                size.cols,
                size.rows,
                u32::from(metrics.cell_width_px),
                u32::from(metrics.cell_height_px),
            )?;
            let _ = native.responses();
            native.state()
        })?;
        Ok(())
    }

    fn set_metrics(
        &mut self,
        _size: PtySize,
        metrics: DisplayMetrics,
    ) -> Result<(), VtBackendError> {
        self.call(move |native| native.set_metrics(metrics))
    }

    fn cursor_position(&self) -> (u16, u16) {
        self.state.cursor
    }
    fn alternate_screen(&self) -> bool {
        self.state.alternate
    }
    fn bracketed_paste(&self) -> bool {
        self.state.paste
    }
    fn can_snapshot(&self) -> bool {
        self.state.ground && !self.state.synchronized_output
    }

    fn frame(&self, size: PtySize) -> Result<BackendFrame, VtBackendError> {
        self.call(move |native| native.frame(size))
    }

    fn render_update(&mut self, size: PtySize) -> Result<BackendUpdate, VtBackendError> {
        self.call(move |native| native.render_update(size))
    }

    fn history_start(&self) -> Result<u64, VtBackendError> {
        self.call(|native| {
            native.history.refresh(&native.terminal)?;
            Ok(native.history.start)
        })
    }

    fn restore_history_start(&mut self, start: u64) -> Result<(), VtBackendError> {
        self.call(move |native| {
            native.history = History {
                start,
                ..History::default()
            };
            native.history.refresh(&native.terminal)
        })
    }

    fn visible_text(&self) -> Result<String, VtBackendError> {
        self.call(|native| visible_text(&native.terminal))
    }

    fn history_tail(&self, limit: usize) -> Result<String, VtBackendError> {
        self.call(move |native| native.history.tail(&native.terminal, limit))
    }

    fn fetch_scrollback(
        &self,
        before_line: u64,
        limit: usize,
    ) -> Result<ScrollbackPage, VtBackendError> {
        self.call(move |native| native.history.page(&native.terminal, before_line, limit))
    }

    fn encode_input(
        &mut self,
        input: &[VtInput],
        size: PtySize,
        metrics: DisplayMetrics,
    ) -> Result<Vec<u8>, VtBackendError> {
        for input in input {
            if let VtInput::Mouse(event) = input
                && (event.col >= size.cols || event.row >= size.rows)
            {
                return Err(VtBackendError::MousePosition);
            }
        }
        let input = input.to_vec();
        self.call(move |native| native.encode(input, size, metrics))
    }
}

fn native_error(error: Error) -> VtBackendError {
    VtBackendError::Native(error.to_string())
}

#[derive(Default)]
struct TerminalState {
    cursor: (u16, u16),
    alternate: bool,
    paste: bool,
    ground: bool,
    synchronized_output: bool,
}

struct NativeTerminal {
    terminal: Terminal,
    render: RenderState,
    rows: render::RowIterator,
    cells: render::CellIterator,
    captured_rows: Vec<CapturedRow>,
    pending_damage: VtRenderDamage,
    pending_rows: Vec<bool>,
    keys: key::Encoder,
    mouse: mouse::Encoder,
    history: History,
}

#[derive(Default)]
struct CapturedRow {
    wrapped: bool,
    cells: Vec<ScreenCell>,
}

impl NativeTerminal {
    fn new(size: PtySize, metrics: DisplayMetrics) -> Result<Self, Error> {
        let mut terminal = Terminal::new(TerminalOptions {
            rows: size.rows,
            cols: size.cols,
            max_scrollback: HISTORY_BYTES,
        })?;
        terminal.set_clipboard_write_policy(terminal::ClipboardWritePolicy::Deny);
        terminal.set_scrollback_max_lines(Some(HISTORY_LINES))?;
        terminal.resize(
            size.cols,
            size.rows,
            u32::from(metrics.cell_width_px),
            u32::from(metrics.cell_height_px),
        )?;
        let mut native = Self {
            terminal,
            render: RenderState::new()?,
            rows: render::RowIterator::new()?,
            cells: render::CellIterator::new()?,
            captured_rows: Vec::new(),
            pending_damage: VtRenderDamage::None,
            pending_rows: Vec::new(),
            keys: key::Encoder::new()?,
            mouse: mouse::Encoder::new()?,
            history: History::default(),
        };
        native.set_metrics(metrics)?;
        Ok(native)
    }

    fn state(&self) -> Result<TerminalState, Error> {
        let terminal = &self.terminal;
        Ok(TerminalState {
            cursor: (terminal.cursor_y()?, terminal.cursor_x()?),
            alternate: terminal.active_screen()? == screen::Screen::Alternate,
            paste: terminal.mode(Mode::BRACKETED_PASTE)?,
            ground: terminal.is_vt_ground()?,
            synchronized_output: terminal.mode(Mode::SYNC_OUTPUT)?,
        })
    }

    fn set_metrics(&mut self, metrics: DisplayMetrics) -> Result<(), Error> {
        self.terminal
            .set_default_fg_color(Some(rgb(metrics.foreground)))?
            .set_default_bg_color(Some(rgb(metrics.background)))?
            .set_default_cursor_color(Some(rgb(metrics.cursor)))?;
        Ok(())
    }

    fn responses(&mut self) -> Vec<Vec<u8>> {
        self.terminal
            .events()
            .filter_map(|event| match event {
                Event::PtyWrite(bytes) => Some(bytes),
                _ => None,
            })
            .collect()
    }

    fn frame(&mut self, size: PtySize) -> Result<BackendFrame, Error> {
        let cursor = self.capture_rows(size)?;
        Ok(BackendFrame {
            cells: self
                .captured_rows
                .iter()
                .flat_map(|row| row.cells.iter().cloned())
                .collect(),
            wrapped_rows: self.captured_rows.iter().map(|row| row.wrapped).collect(),
            cursor,
            input_modes: input_modes(&self.terminal)?,
            ansi: ansi_snapshot(&self.terminal)?,
        })
    }

    fn render_update(&mut self, size: PtySize) -> Result<BackendUpdate, Error> {
        let cursor = self.capture_rows(size)?;
        let rows = self
            .pending_rows
            .iter_mut()
            .enumerate()
            .filter_map(|(row, dirty)| {
                if !std::mem::take(dirty) {
                    return None;
                }
                let captured = &self.captured_rows[row];
                Some(VtRenderRow {
                    row: row as u16,
                    wrapped: captured.wrapped,
                    cells: captured.cells.clone(),
                })
            })
            .collect();
        let input_modes = input_modes(&self.terminal)?;
        Ok(BackendUpdate {
            damage: std::mem::take(&mut self.pending_damage),
            rows,
            cursor,
            input_modes,
        })
    }

    fn capture_rows(&mut self, size: PtySize) -> Result<ScreenCursor, Error> {
        let snapshot = self.render.update(&self.terminal)?;
        let cursor = snapshot.cursor()?;
        if self.captured_rows.len() != usize::from(size.rows) {
            self.captured_rows
                .resize_with(usize::from(size.rows), CapturedRow::default);
            self.pending_rows.resize(usize::from(size.rows), false);
            snapshot.set_dirty(render::Dirty::Full)?;
        }
        let damage = match snapshot.dirty()? {
            render::Dirty::Clean => VtRenderDamage::None,
            render::Dirty::Partial => VtRenderDamage::Rows,
            render::Dirty::Full => VtRenderDamage::Full,
        };
        if damage == VtRenderDamage::Full || self.pending_damage == VtRenderDamage::None {
            self.pending_damage = damage;
        }
        let mut iteration = self.rows.update(&snapshot)?;
        while let Some((index, row)) = iteration.next_dirty() {
            let target = self
                .captured_rows
                .get_mut(usize::from(index))
                .ok_or(Error::InvalidValue)?;
            target.wrapped = row.raw_row()?.is_wrapped()?;
            target.cells.clear();
            let mut cells = self.cells.update(row)?;
            while let Some(cell) = cells.next() {
                target.cells.push(screen_cell(cell)?);
            }
            self.pending_rows[usize::from(index)] = true;
        }
        snapshot.clean()?;
        let (row, col) = cursor.viewport.map_or((0, 0), |point| (point.y, point.x));
        Ok(ScreenCursor {
            row,
            col,
            visible: cursor.visible,
            style: cursor_style(cursor),
        })
    }

    fn encode(
        &mut self,
        events: Vec<VtInput>,
        size: PtySize,
        metrics: DisplayMetrics,
    ) -> Result<Vec<u8>, Error> {
        let mut output = Vec::new();
        self.keys.set_options_from_terminal(&self.terminal);
        self.mouse.set_options_from_terminal(&self.terminal);
        let cell_width = u32::from(metrics.cell_width_px.max(1));
        let cell_height = u32::from(metrics.cell_height_px.max(1));
        self.mouse.set_size(mouse::EncoderSize {
            screen_width: u32::from(size.cols) * cell_width,
            screen_height: u32::from(size.rows) * cell_height,
            cell_width,
            cell_height,
            padding_top: 0,
            padding_bottom: 0,
            padding_left: 0,
            padding_right: 0,
        });
        for event in events {
            match event {
                VtInput::Key(event) => self.keys.encode_to_vec(&key_event(event)?, &mut output)?,
                VtInput::Mouse(event) => {
                    self.mouse.set_any_button_pressed(
                        event.button.is_some() && event.action != MouseAction::Release,
                    );
                    self.mouse.encode_to_vec(
                        &mouse_event(event, cell_width, cell_height)?,
                        &mut output,
                    )?;
                }
            }
        }
        Ok(output)
    }
}

fn rgb([r, g, b]: [u8; 3]) -> style::RgbColor {
    style::RgbColor { r, g, b }
}

fn to_color(color: style::StyleColor) -> Color {
    match color {
        style::StyleColor::None => Color::Default,
        style::StyleColor::Palette(index) => Color::Idx(index.0),
        style::StyleColor::Rgb(style::RgbColor { r, g, b }) => Color::Rgb(r, g, b),
    }
}

fn screen_cell(cell: &render::CellIteration<'_>) -> Result<ScreenCell, Error> {
    let raw = cell.raw_cell()?;
    let mut text = String::new();
    if raw.has_text()? {
        cell.graphemes_utf8(&mut text)?;
    }
    let style = cell.style()?;
    let wide = raw.wide()?;
    let background = match raw.content_tag()? {
        screen::CellContentTag::BgColorPalette => Color::Idx(raw.bg_color_palette()?.0),
        screen::CellContentTag::BgColorRgb => {
            let style::RgbColor { r, g, b } = raw.bg_color_rgb()?;
            Color::Rgb(r, g, b)
        }
        _ => to_color(style.bg_color),
    };
    Ok(ScreenCell {
        text,
        wide: wide == screen::CellWide::Wide,
        wide_continuation: matches!(
            wide,
            screen::CellWide::SpacerTail | screen::CellWide::SpacerHead
        ),
        foreground: to_color(style.fg_color),
        background,
        bold: style.bold,
        dim: style.faint,
        italic: style.italic,
        underline: style.underline != style::Underline::None,
        inverse: style.inverse,
    })
}

fn cursor_style(cursor: render::Cursor) -> CursorStyle {
    match (cursor.visual_style, cursor.blinking) {
        (render::CursorVisualStyle::Bar, true) => CursorStyle::BlinkVerticalBar,
        (render::CursorVisualStyle::Bar, false) => CursorStyle::SteadyVerticalBar,
        (render::CursorVisualStyle::Underline, true) => CursorStyle::BlinkUnderline,
        (render::CursorVisualStyle::Underline, false) => CursorStyle::SteadyUnderline,
        (_, true) => CursorStyle::BlinkBlock,
        (_, false) => CursorStyle::SteadyBlock,
    }
}

fn input_modes(terminal: &Terminal) -> Result<InputModes, Error> {
    let mouse_mode = if terminal.mode(Mode::ANY_MOUSE)? {
        MouseProtocolMode::AnyMotion
    } else if terminal.mode(Mode::BUTTON_MOUSE)? {
        MouseProtocolMode::ButtonMotion
    } else if terminal.mode(Mode::NORMAL_MOUSE)? {
        MouseProtocolMode::PressRelease
    } else if terminal.mode(Mode::X10_MOUSE)? {
        MouseProtocolMode::Press
    } else {
        MouseProtocolMode::None
    };
    let mouse_encoding =
        if terminal.mode(Mode::SGR_MOUSE)? || terminal.mode(Mode::SGR_PIXELS_MOUSE)? {
            MouseProtocolEncoding::Sgr
        } else if terminal.mode(Mode::UTF8_MOUSE)? {
            MouseProtocolEncoding::Utf8
        } else {
            MouseProtocolEncoding::Default
        };
    Ok(InputModes {
        application_cursor: terminal.mode(Mode::DECCKM)?,
        application_keypad: terminal.mode(Mode::KEYPAD_KEYS)?,
        bracketed_paste: terminal.mode(Mode::BRACKETED_PASTE)?,
        mouse_mode,
        mouse_encoding,
    })
}

fn key_event(event: KeyEvent) -> Result<key::Event, Error> {
    let mut native = key::Event::new()?;
    let action = match event.action {
        KeyAction::Press => key::Action::Press,
        KeyAction::Repeat => key::Action::Repeat,
        KeyAction::Release => key::Action::Release,
    };
    let code = match event.code {
        KeyCode::Enter => key::Key::Enter,
        KeyCode::Escape => key::Key::Escape,
        KeyCode::Backspace => key::Key::Backspace,
        KeyCode::Tab => key::Key::Tab,
        KeyCode::Up => key::Key::ArrowUp,
        KeyCode::Down => key::Key::ArrowDown,
        KeyCode::Left => key::Key::ArrowLeft,
        KeyCode::Right => key::Key::ArrowRight,
        KeyCode::Home => key::Key::Home,
        KeyCode::End => key::Key::End,
        KeyCode::Insert => key::Key::Insert,
        KeyCode::Delete => key::Key::Delete,
        KeyCode::PageUp => key::Key::PageUp,
        KeyCode::PageDown => key::Key::PageDown,
        KeyCode::Character(ch) => {
            native
                .set_utf8(Some(ch.to_string()))
                .set_unshifted_codepoint(ch.to_ascii_lowercase());
            physical_key(ch)
        }
    };
    native
        .set_action(action)
        .set_key(code)
        .set_mods(modifiers(event.modifiers));
    Ok(native)
}

fn physical_key(ch: char) -> key::Key {
    use key::Key;
    const ALPHABET: [Key; 26] = [
        Key::A,
        Key::B,
        Key::C,
        Key::D,
        Key::E,
        Key::F,
        Key::G,
        Key::H,
        Key::I,
        Key::J,
        Key::K,
        Key::L,
        Key::M,
        Key::N,
        Key::O,
        Key::P,
        Key::Q,
        Key::R,
        Key::S,
        Key::T,
        Key::U,
        Key::V,
        Key::W,
        Key::X,
        Key::Y,
        Key::Z,
    ];
    const DIGITS: [Key; 10] = [
        Key::Digit0,
        Key::Digit1,
        Key::Digit2,
        Key::Digit3,
        Key::Digit4,
        Key::Digit5,
        Key::Digit6,
        Key::Digit7,
        Key::Digit8,
        Key::Digit9,
    ];
    match ch.to_ascii_lowercase() {
        ch @ 'a'..='z' => ALPHABET[usize::from(ch as u8 - b'a')],
        ch @ '0'..='9' => DIGITS[usize::from(ch as u8 - b'0')],
        ' ' => Key::Space,
        _ => Key::Unidentified,
    }
}

fn modifiers(modifiers: KeyModifiers) -> key::Mods {
    let mut native = key::Mods::empty();
    native.set(key::Mods::SHIFT, modifiers.shift);
    native.set(key::Mods::ALT, modifiers.alt);
    native.set(key::Mods::CTRL, modifiers.control);
    native.set(key::Mods::SUPER, modifiers.super_key);
    native
}

fn mouse_event(
    event: MouseEvent,
    cell_width: u32,
    cell_height: u32,
) -> Result<mouse::Event, Error> {
    let mut native = mouse::Event::new()?;
    let action = match event.action {
        MouseAction::Press => mouse::Action::Press,
        MouseAction::Release => mouse::Action::Release,
        MouseAction::Motion => mouse::Action::Motion,
    };
    let button = event.button.map(|button| match button {
        MouseButton::Left => mouse::Button::Left,
        MouseButton::Middle => mouse::Button::Middle,
        MouseButton::Right => mouse::Button::Right,
        MouseButton::WheelUp => mouse::Button::Four,
        MouseButton::WheelDown => mouse::Button::Five,
    });
    native
        .set_action(action)
        .set_button(button)
        .set_mods(modifiers(event.modifiers))
        .set_position(mouse::Position {
            x: (u32::from(event.col) * cell_width + cell_width / 2) as f32,
            y: (u32::from(event.row) * cell_height + cell_height / 2) as f32,
        });
    Ok(native)
}

fn visible_text(terminal: &Terminal) -> Result<String, Error> {
    let selection = active_selection(terminal)?;
    let options = fmt::FormatterOptions::new()
        .with_trim(true)
        .with_unwrap(true)
        .with_selection(&selection);
    let bytes = fmt::Formatter::new(terminal, options)?.format_alloc()?;
    Ok(normalize_text(&bytes))
}

fn normalize_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end_matches('\n')
        .to_owned()
}

fn active_selection(terminal: &Terminal) -> Result<selection::Selection<'_>, Error> {
    let start = terminal.grid_ref(Point::Active(PointCoordinate { x: 0, y: 0 }))?;
    let end = terminal.grid_ref(Point::Active(PointCoordinate {
        x: terminal.cols()? - 1,
        y: u32::from(terminal.rows()? - 1),
    }))?;
    Ok(selection::Selection::new(start, end, false))
}

fn write_ansi(terminal: &Terminal, output: &mut Vec<u8>) -> Result<(), Error> {
    let active = active_selection(terminal)?;
    let options = fmt::FormatterOptions::new()
        .with_format(fmt::Format::Vt)
        .with_unwrap(true)
        .with_selection(&active)
        .with_modes(true)
        .with_cursor(true)
        .with_style(true)
        .with_scrolling_region(true)
        .with_keyboard(true)
        .with_kitty_keyboard(true)
        .with_charsets(true);
    let formatted = fmt::Formatter::new(terminal, options)?.format_alloc()?;
    output.extend_from_slice(b"\x1b[H\x1b[2J");
    for (index, byte) in formatted.iter().copied().enumerate() {
        if byte == b'\n' && (index == 0 || formatted[index - 1] != b'\r') {
            output.push(b'\r');
        }
        output.push(byte);
    }
    Ok(())
}

fn ansi_snapshot(terminal: &Terminal) -> Result<Vec<u8>, Error> {
    let mut output = Vec::new();
    if terminal.active_screen()? == screen::Screen::Alternate {
        // Restore an independent native copy to seed the Viewer's hidden primary screen.
        let state = snapshot::encode(terminal)?;
        let mut primary = snapshot::Decoder::from_slice(&state).decode()?;
        primary.vt_write(b"\x1b[?1049l");
        write_ansi(&primary, &mut output)?;
        output.extend_from_slice(b"\x1b[?1049h");
    }
    write_ansi(terminal, &mut output)?;
    Ok(output)
}

#[derive(Default)]
struct History {
    start: u64,
    count: usize,
    tail: Option<screen::TrackedGridRef>,
}

impl History {
    fn invalidate(&mut self) -> Result<(), Error> {
        self.start = self
            .start
            .checked_add(self.count as u64)
            .ok_or(Error::InvalidValue)?;
        self.count = 0;
        self.tail = None;
        Ok(())
    }

    fn refresh(&mut self, terminal: &Terminal) -> Result<(), Error> {
        if terminal.active_screen()? == screen::Screen::Alternate {
            return Ok(());
        }
        let count = terminal.scrollback_rows()?;
        if count == 0 {
            return self.invalidate();
        }
        if let Some(tail) = &self.tail {
            let previous_last = self.start + self.count as u64 - 1;
            if let Some(indices) = tail.point(PointSpace::History)? {
                self.start = previous_last
                    .checked_sub(u64::from(indices.y))
                    .unwrap_or(previous_last + 1);
            } else {
                self.invalidate()?;
            }
        }
        self.start
            .checked_add(count as u64)
            .ok_or(Error::InvalidValue)?;
        self.count = count;
        self.tail = Some(terminal.track_grid_ref(Point::History(PointCoordinate {
            x: 0,
            y: (count - 1) as u32,
        }))?);
        Ok(())
    }

    fn tail(&mut self, terminal: &Terminal, limit: usize) -> Result<String, Error> {
        self.refresh(terminal)?;
        if self.count == 0 || limit == 0 {
            return Ok(String::new());
        }
        let lines = history_selection(terminal, self.count.saturating_sub(limit), self.count - 1)?;
        let options = fmt::FormatterOptions::new()
            .with_trim(true)
            .with_selection(&lines);
        let bytes = fmt::Formatter::new(terminal, options)?.format_alloc()?;
        Ok(normalize_text(&bytes))
    }

    fn page(
        &mut self,
        terminal: &Terminal,
        before_line: u64,
        limit: usize,
    ) -> Result<ScrollbackPage, Error> {
        if terminal.active_screen()? == screen::Screen::Alternate {
            return Ok(ScrollbackPage {
                lines: Vec::new(),
                next_before: None,
                truncated: true,
            });
        }
        self.refresh(terminal)?;
        let end = before_line
            .saturating_sub(self.start)
            .min(self.count as u64) as usize;
        let start = end.saturating_sub(limit.min(PAGE_LINES));
        let lines = (start..end)
            .map(|row| {
                let selected = history_selection(terminal, row, row)?;
                let text = fmt::FormatterOptions::new()
                    .with_trim(true)
                    .with_selection(&selected);
                let ansi = fmt::FormatterOptions::new()
                    .with_format(fmt::Format::Vt)
                    .with_trim(true)
                    .with_selection(&selected);
                Ok(ScrollbackLine {
                    line: self.start + row as u64,
                    text: normalize_text(&fmt::Formatter::new(terminal, text)?.format_alloc()?),
                    ansi: String::from_utf8_lossy(
                        &fmt::Formatter::new(terminal, ansi)?.format_alloc()?,
                    )
                    .into_owned(),
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(ScrollbackPage {
            lines,
            next_before: (start != 0 && start < end).then_some(self.start + start as u64),
            truncated: start == 0 && self.start != 0,
        })
    }
}

fn history_selection(
    terminal: &Terminal,
    start: usize,
    end: usize,
) -> Result<selection::Selection<'_>, Error> {
    let start = terminal.grid_ref(Point::History(PointCoordinate {
        x: 0,
        y: start as u32,
    }))?;
    let end = terminal.grid_ref(Point::History(PointCoordinate {
        x: terminal.cols()? - 1,
        y: end as u32,
    }))?;
    Ok(selection::Selection::new(start, end, false))
}

#[cfg(test)]
mod tests {
    use crate::vt::{Vt, VtBackendKind};

    use super::*;

    fn ghostty(size: PtySize) -> Vt {
        Vt::with_backend(size, VtBackendKind::Ghostty).unwrap()
    }

    #[test]
    fn native_render_reports_dirty_rows_and_waits_for_synchronized_redraw() {
        let size = PtySize { rows: 4, cols: 10 };
        let mut vt = ghostty(size);
        let initial = vt.render_update().unwrap().unwrap();
        assert_eq!(initial.damage, VtRenderDamage::Full);
        assert_eq!(initial.rows.len(), usize::from(size.rows));
        vt.feed(b"base");
        let changed = vt.render_update().unwrap().unwrap();
        assert_eq!(changed.damage, VtRenderDamage::Rows);
        assert_eq!(changed.rows.len(), 1);
        assert_eq!(changed.rows[0].row, 0);
        assert_eq!(changed.rows[0].cells[0].text, "b");
        assert!(vt.render_update().unwrap().is_none());

        vt.feed(b"\x1b[?2026h\x1b[2;1Hpart");
        assert!(vt.render_update().unwrap().is_none());
        assert!(vt.snapshot().is_none());
        vt.feed(b"ial\x1b[?2026l");
        assert!(vt.snapshot().is_some());
        let changed = vt.render_update().unwrap().unwrap();
        // Ghostty marks both the old and new cursor rows dirty after a move.
        assert!(changed.rows.len() < usize::from(size.rows));
        assert!(changed.rows.iter().any(|row| row.row == 1));
        assert_eq!(vt.read_screen(0).visible_text, "base\npartial");
    }

    #[test]
    fn native_encoders_follow_negotiated_keyboard_and_mouse_modes() {
        let mut vt = ghostty(PtySize::default());
        let enter = VtInput::Key(KeyEvent::press(KeyCode::Enter));
        assert_eq!(vt.encode_input(&[enter]).unwrap(), b"\r");
        vt.feed(b"\x1b[>11u");
        assert_eq!(vt.encode_input(&[enter]).unwrap(), b"\x1b[13u");
        let query = vt.feed(b"\x1b[?u");
        assert_eq!(query.filtered, b"");
        assert_eq!(query.responses, [b"\x1b[?11u".to_vec()]);

        let mouse = VtInput::Mouse(MouseEvent {
            row: 2,
            col: 3,
            button: Some(MouseButton::Left),
            action: MouseAction::Press,
            modifiers: KeyModifiers::default(),
        });
        assert!(vt.encode_input(&[mouse]).unwrap().is_empty());
        vt.feed(b"\x1b[?1000;1006h");
        assert_eq!(vt.encode_input(&[mouse]).unwrap(), b"\x1b[<0;4;3M");
    }

    #[test]
    fn native_formatter_reseeds_both_screens_and_preserves_grapheme_reflow() {
        let mut vt = ghostty(PtySize { rows: 4, cols: 12 });
        vt.feed("primary-界-A-long-line".as_bytes());
        vt.feed(b"\x1b[?1049h");
        vt.feed("\x1b[1;31mA👩‍🚀B".as_bytes());
        vt.resize(PtySize { rows: 5, cols: 8 });
        let snapshot = vt.snapshot().unwrap();
        assert!(
            snapshot
                .cells
                .iter()
                .any(|cell| cell.text == "👩‍🚀" && cell.wide)
        );
        let mut viewer = ghostty(snapshot.size);
        viewer.feed(&snapshot.ansi);
        assert!(viewer.snapshot().unwrap().alt_screen);
        assert_eq!(
            viewer.read_screen(0).visible_text,
            vt.read_screen(0).visible_text
        );
        viewer.feed(b"\x1b[?1049l");
        vt.feed(b"\x1b[?1049l");
        let actual = vt.read_screen(0).visible_text;
        assert_eq!(viewer.read_screen(0).visible_text, actual);
        assert_eq!(actual.replace('\n', ""), "primary-界-A-long-line");
    }

    #[test]
    fn native_checkpoint_preserves_scrollback_ids_after_clear() {
        let mut vt = ghostty(PtySize { rows: 2, cols: 10 });
        vt.feed(b"zero\r\none\r\ntwo\r\nthree\r\nfour");
        assert_eq!(vt.fetch_scrollback(u64::MAX, 1).lines[0].line, 2);
        vt.feed(b"\x1b[3Jfive\r\nsix");
        let old = vt.fetch_scrollback(u64::MAX, 2);
        let bytes = postcard::to_stdvec(&vt.checkpoint().unwrap()).unwrap();
        let mut restored = Vt::restore(postcard::from_bytes(&bytes).unwrap()).unwrap();
        assert_eq!(restored.backend(), VtBackendKind::Ghostty);
        assert_eq!(restored.fetch_scrollback(u64::MAX, 2), old);
        let followup = b"\r\nseven\r\neight";
        restored.feed(followup);
        vt.feed(followup);
        assert_eq!(
            restored.fetch_scrollback(u64::MAX, 10),
            vt.fetch_scrollback(u64::MAX, 10)
        );
    }
}
