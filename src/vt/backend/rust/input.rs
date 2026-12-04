use std::io::Write as _;

use crate::PtySize;
use crate::vt::{DisplayMetrics, InputModes, MouseProtocolEncoding, MouseProtocolMode};

use crate::vt::{
    KeyAction, KeyCode, KeyEvent, KeyModifiers, MouseAction, MouseButton, MouseEvent,
    VtBackendError, VtInput,
};

/// Extra DEC modes that the active-grid parser does not represent.
#[derive(Clone, Copy, Default)]
pub(super) struct Modes(u8);

impl Modes {
    const BACKSPACE: u8 = 1;
    const PIXEL_MOUSE: u8 = 2;
    const SYNCHRONIZED: u8 = 4;

    pub(super) fn set(&mut self, mode: u16, enabled: bool) {
        let flag = match mode {
            67 => Self::BACKSPACE,
            1005 | 1006 if enabled => {
                // The latest enabled mouse encoding supersedes the earlier one.
                self.0 &= !Self::PIXEL_MOUSE;
                return;
            }
            1016 => Self::PIXEL_MOUSE,
            2026 => Self::SYNCHRONIZED,
            _ => return,
        };
        if enabled {
            self.0 |= flag;
        } else {
            self.0 &= !flag;
        }
    }

    pub(super) fn synchronized(self) -> bool {
        self.0 & Self::SYNCHRONIZED != 0
    }

    pub(super) fn report(self, mode: u16) -> Option<bool> {
        match mode {
            67 => Some(self.0 & Self::BACKSPACE != 0),
            1016 => Some(self.0 & Self::PIXEL_MOUSE != 0),
            2026 => Some(self.synchronized()),
            _ => None,
        }
    }

    pub(super) fn append_ansi(self, output: &mut Vec<u8>) {
        output.extend_from_slice(if self.0 & Self::BACKSPACE == 0 {
            b"\x1b[?67l"
        } else {
            b"\x1b[?67h"
        });
        output.extend_from_slice(if self.0 & Self::PIXEL_MOUSE == 0 {
            b"\x1b[?1016l"
        } else {
            b"\x1b[?1016h"
        });
    }

    pub(super) fn encode(
        self,
        input: &[VtInput],
        screen: InputModes,
        size: PtySize,
        metrics: DisplayMetrics,
    ) -> Result<Vec<u8>, VtBackendError> {
        let keys = KeyEncoder {
            application_cursor: screen.application_cursor,
            backspace: if self.0 & Self::BACKSPACE != 0 {
                8
            } else {
                127
            },
        };
        let mouse = MouseEncoder {
            tracking: screen.mouse_mode,
            encoding: screen.mouse_encoding,
            pixels: self.0 & Self::PIXEL_MOUSE != 0,
            size,
            metrics,
        };
        let mut output = Vec::new();
        for event in input {
            match *event {
                VtInput::Key(key) => keys.encode(key, &mut output)?,
                VtInput::Mouse(event) => mouse.encode(event, &mut output)?,
            }
        }
        Ok(output)
    }
}

struct KeyEncoder {
    application_cursor: bool,
    backspace: u8,
}

impl KeyEncoder {
    fn encode(&self, event: KeyEvent, output: &mut Vec<u8>) -> Result<(), VtBackendError> {
        if event.action == KeyAction::Release {
            return Ok(());
        }
        if event.modifiers.super_key {
            return Err(VtBackendError::UnsupportedInput);
        }
        let modifiers = event.modifiers;
        let parameter = u8::from(modifiers.shift)
            + 2 * u8::from(modifiers.alt)
            + 4 * u8::from(modifiers.control)
            + 1;
        let cursor = match event.code {
            KeyCode::Up => Some(b'A'),
            KeyCode::Down => Some(b'B'),
            KeyCode::Right => Some(b'C'),
            KeyCode::Left => Some(b'D'),
            KeyCode::End => Some(b'F'),
            KeyCode::Home => Some(b'H'),
            _ => None,
        };
        if let Some(code) = cursor {
            if parameter > 1 {
                write!(output, "\x1b[1;{parameter}{}", char::from(code)).expect("Vec write");
            } else {
                output.extend_from_slice(&[
                    b'\x1b',
                    if self.application_cursor { b'O' } else { b'[' },
                    code,
                ]);
            }
            return Ok(());
        }
        let editing = match event.code {
            KeyCode::Insert => Some(2),
            KeyCode::Delete => Some(3),
            KeyCode::PageUp => Some(5),
            KeyCode::PageDown => Some(6),
            _ => None,
        };
        if let Some(code) = editing {
            if parameter == 1 {
                write!(output, "\x1b[{code}~").expect("Vec write");
            } else {
                write!(output, "\x1b[{code};{parameter}~").expect("Vec write");
            }
            return Ok(());
        }
        if modifiers.alt {
            output.push(b'\x1b');
        }
        match event.code {
            KeyCode::Enter => output.push(b'\r'),
            KeyCode::Escape => output.push(b'\x1b'),
            KeyCode::Backspace => output.push(if modifiers.control { 8 } else { self.backspace }),
            KeyCode::Tab if modifiers.shift => output.extend_from_slice(b"\x1b[Z"),
            KeyCode::Tab => output.push(b'\t'),
            KeyCode::Character(char) if modifiers.control => {
                output.push(control_byte(char).ok_or(VtBackendError::UnsupportedInput)?);
            }
            KeyCode::Character(char) => {
                output.extend_from_slice(char.encode_utf8(&mut [0; 4]).as_bytes())
            }
            _ => unreachable!("cursor and editing keys were handled"),
        }
        Ok(())
    }
}

fn control_byte(char: char) -> Option<u8> {
    match char.to_ascii_uppercase() {
        '@'..='_' => Some(char.to_ascii_uppercase() as u8 & 0x1f),
        ' ' | '2' => Some(0),
        '3' => Some(27),
        '4' => Some(28),
        '5' => Some(29),
        '6' => Some(30),
        '7' | '/' => Some(31),
        '8' | '?' => Some(127),
        _ => None,
    }
}

struct MouseEncoder {
    tracking: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
    pixels: bool,
    size: PtySize,
    metrics: DisplayMetrics,
}

impl MouseEncoder {
    fn encode(&self, event: MouseEvent, output: &mut Vec<u8>) -> Result<(), VtBackendError> {
        if !self.should_report(event) {
            return Ok(());
        }
        if event.row >= self.size.rows || event.col >= self.size.cols {
            return Err(VtBackendError::MousePosition);
        }
        let sgr = self.pixels || self.encoding == MouseProtocolEncoding::Sgr;
        let button = if !sgr && event.action == MouseAction::Release {
            3
        } else {
            match event.button {
                Some(MouseButton::Left) => 0,
                Some(MouseButton::Middle) => 1,
                Some(MouseButton::Right) => 2,
                Some(MouseButton::WheelUp) => 64,
                Some(MouseButton::WheelDown) => 65,
                None => 3,
            }
        };
        let code = button
            + modifier_bits(event.modifiers)
            + if event.action == MouseAction::Motion {
                32
            } else {
                0
            };
        let (x, y) = if self.pixels {
            let width = u32::from(self.metrics.cell_width_px.max(1));
            let height = u32::from(self.metrics.cell_height_px.max(1));
            (
                u32::from(event.col) * width + width / 2 + 1,
                u32::from(event.row) * height + height / 2 + 1,
            )
        } else {
            (u32::from(event.col) + 1, u32::from(event.row) + 1)
        };
        if sgr {
            let final_char = if event.action == MouseAction::Release {
                'm'
            } else {
                'M'
            };
            write!(output, "\x1b[<{code};{x};{y}{final_char}").expect("Vec write");
        } else {
            append_legacy(self.encoding, [u32::from(code), x, y], output)?;
        }
        Ok(())
    }

    fn should_report(&self, event: MouseEvent) -> bool {
        let wheel = matches!(
            event.button,
            Some(MouseButton::WheelUp | MouseButton::WheelDown)
        );
        if wheel && event.action != MouseAction::Press {
            return false;
        }
        match (self.tracking, event.action) {
            (MouseProtocolMode::None, _) => false,
            (MouseProtocolMode::Press, _) => event.action == MouseAction::Press,
            (MouseProtocolMode::PressRelease, MouseAction::Motion) => false,
            (MouseProtocolMode::ButtonMotion, MouseAction::Motion) => event.button.is_some(),
            _ => true,
        }
    }
}

fn modifier_bits(modifiers: KeyModifiers) -> u8 {
    4 * u8::from(modifiers.shift) + 8 * u8::from(modifiers.alt) + 16 * u8::from(modifiers.control)
}

fn append_legacy(
    encoding: MouseProtocolEncoding,
    numbers: [u32; 3],
    output: &mut Vec<u8>,
) -> Result<(), VtBackendError> {
    match encoding {
        MouseProtocolEncoding::Default => {
            let values = numbers
                .map(|value| u8::try_from(value + 32).map_err(|_| VtBackendError::MousePosition));
            let [button, x, y] = values;
            output.extend_from_slice(&[b'\x1b', b'[', b'M', button?, x?, y?]);
        }
        MouseProtocolEncoding::Utf8 => {
            if numbers.iter().any(|value| *value > 2015) {
                return Err(VtBackendError::MousePosition);
            }
            output.extend_from_slice(b"\x1b[M");
            for value in numbers {
                let value = char::from_u32(value + 32).expect("validated mouse coordinate");
                output.extend_from_slice(value.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
        MouseProtocolEncoding::Sgr => unreachable!("SGR has an independent encoder"),
    }
    Ok(())
}
