#[cfg(feature = "ghostty-vt")]
mod ghostty;
mod rust;

use super::{DisplayMetrics, InputModes, ScreenCell, ScreenCursor, ScrollbackPage};
use crate::PtySize;

pub(super) const HISTORY_BYTES: usize = 4 * 1024 * 1024;
pub(super) const HISTORY_LINES: usize = 8192;
pub(super) const PAGE_LINES: usize = 512;

/// Stable identity of the VT implementation used to create a checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum VtBackendKind {
    Rust,
    Ghostty,
}

impl Default for VtBackendKind {
    fn default() -> Self {
        if cfg!(feature = "ghostty-vt") {
            Self::Ghostty
        } else {
            Self::Rust
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum VtBackendError {
    #[error("invalid terminal size")]
    InvalidSize,
    #[error("the Ghostty VT backend requires the ghostty-vt feature")]
    Unavailable,
    #[error("the selected terminal backend cannot encode this input event")]
    UnsupportedInput,
    #[error("mouse position is outside the terminal")]
    MousePosition,
    #[error("terminal backend worker is unavailable")]
    WorkerStopped,
    #[error("terminal backend failed: {0}")]
    Native(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum KeyCode {
    Enter,
    Escape,
    Backspace,
    Tab,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    Character(char),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KeyModifiers {
    pub shift: bool,
    pub alt: bool,
    pub control: bool,
    pub super_key: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum KeyAction {
    Press,
    Repeat,
    Release,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub action: KeyAction,
    pub modifiers: KeyModifiers,
}

impl KeyEvent {
    pub fn press(code: KeyCode) -> Self {
        Self {
            code,
            action: KeyAction::Press,
            modifiers: KeyModifiers::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MouseEvent {
    pub row: u16,
    pub col: u16,
    pub button: Option<MouseButton>,
    pub action: MouseAction,
    pub modifiers: KeyModifiers,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum VtInput {
    Key(KeyEvent),
    Mouse(MouseEvent),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VtRenderDamage {
    #[default]
    None,
    Rows,
    Full,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VtRenderRow {
    pub row: u16,
    pub wrapped: bool,
    pub cells: Vec<ScreenCell>,
}

pub(super) struct BackendUpdate {
    pub damage: VtRenderDamage,
    pub rows: Vec<VtRenderRow>,
    pub cursor: ScreenCursor,
    pub input_modes: InputModes,
}

pub(super) struct BackendFrame {
    pub cells: Vec<ScreenCell>,
    pub wrapped_rows: Vec<bool>,
    pub cursor: ScreenCursor,
    pub input_modes: InputModes,
    pub ansi: Vec<u8>,
}

/// Owns emulation after shared protocol filtering. Native handles never cross this seam.
pub(super) trait VtBackend: Send {
    fn write(&mut self, bytes: &[u8]);
    fn write_csi(&mut self, body: &[u8]) {
        self.write(b"\x1b[");
        self.write(body);
    }
    fn write_query(&mut self, _bytes: &[u8]) {}
    fn before_mode(&mut self, _mode: u16, _enabled: bool) {}
    fn clear_scrollback(&mut self) {}
    fn reset(&mut self) {}
    fn flush(&mut self) -> Result<Vec<Vec<u8>>, VtBackendError> {
        Ok(Vec::new())
    }
    fn resize(&mut self, size: PtySize, metrics: DisplayMetrics) -> Result<(), VtBackendError>;
    fn set_metrics(
        &mut self,
        _size: PtySize,
        _metrics: DisplayMetrics,
    ) -> Result<(), VtBackendError> {
        Ok(())
    }
    fn cursor_position(&self) -> (u16, u16);
    fn alternate_screen(&self) -> bool;
    fn bracketed_paste(&self) -> bool;
    fn can_snapshot(&self) -> bool {
        true
    }
    fn frame(&self, size: PtySize) -> Result<BackendFrame, VtBackendError>;
    fn render_update(&mut self, size: PtySize) -> Result<BackendUpdate, VtBackendError> {
        let frame = self.frame(size)?;
        let mut cells = frame.cells.into_iter();
        let rows = frame
            .wrapped_rows
            .into_iter()
            .enumerate()
            .map(|(row, wrapped)| VtRenderRow {
                row: row as u16,
                wrapped,
                cells: cells.by_ref().take(usize::from(size.cols)).collect(),
            })
            .collect();
        Ok(BackendUpdate {
            damage: VtRenderDamage::Full,
            rows,
            cursor: frame.cursor,
            input_modes: frame.input_modes,
        })
    }
    fn history_start(&self) -> Result<u64, VtBackendError> {
        Ok(0)
    }
    fn restore_history_start(&mut self, _start: u64) -> Result<(), VtBackendError> {
        Ok(())
    }
    fn visible_text(&self) -> Result<String, VtBackendError>;
    fn history_tail(&self, limit: usize) -> Result<String, VtBackendError>;
    fn fetch_scrollback(
        &self,
        before_line: u64,
        limit: usize,
    ) -> Result<ScrollbackPage, VtBackendError>;
    fn encode_input(
        &mut self,
        input: &[VtInput],
        size: PtySize,
        metrics: DisplayMetrics,
    ) -> Result<Vec<u8>, VtBackendError>;
}

pub(super) fn open(
    kind: VtBackendKind,
    size: PtySize,
    _metrics: DisplayMetrics,
) -> Result<Box<dyn VtBackend>, VtBackendError> {
    match kind {
        VtBackendKind::Rust => Ok(Box::new(rust::RustBackend::new(size))),
        VtBackendKind::Ghostty => {
            #[cfg(feature = "ghostty-vt")]
            {
                Ok(Box::new(ghostty::GhosttyBackend::new(size, _metrics)?))
            }
            #[cfg(not(feature = "ghostty-vt"))]
            {
                Err(VtBackendError::Unavailable)
            }
        }
    }
}
