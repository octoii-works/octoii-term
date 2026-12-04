//! Bounded framing for the renderer and the untrusted Viewer byte stream.

const MAX_SEQUENCE: usize = 4096;

pub(super) enum Token<'a> {
    Text(&'a [u8]),
    Escape(&'a [u8]),
    Csi(&'a [u8]),
    Osc(&'a [u8]),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Escape,
    Csi,
    Osc,
    DiscardString,
}

#[derive(Default)]
pub(super) struct Framer {
    state: State,
    sequence: Vec<u8>,
    overflowed: bool,
    string_escape: bool,
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_width: usize,
}

impl Framer {
    pub(super) fn at_ground(&self) -> bool {
        self.state == State::Ground && self.utf8_len == 0
    }

    pub(super) fn advance(&mut self, mut input: &[u8], mut emit: impl FnMut(Token<'_>)) {
        while let Some((&byte, rest)) = input.split_first() {
            if self.at_ground() && matches!(byte, b' '..=b'~') {
                let end = input
                    .iter()
                    .position(|byte| !matches!(byte, b' '..=b'~'))
                    .unwrap_or(input.len());
                emit(Token::Text(&input[..end]));
                input = &input[end..];
                continue;
            }
            self.advance_byte(byte, &mut emit);
            input = rest;
        }
    }

    fn advance_byte(&mut self, byte: u8, emit: &mut impl FnMut(Token<'_>)) {
        if self.utf8_len != 0 {
            if matches!(byte, 0x80..=0xbf) {
                self.utf8[self.utf8_len] = byte;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_width {
                    let utf8 = self.utf8;
                    let bytes = &utf8[..self.utf8_len];
                    self.utf8_len = 0;
                    match str::from_utf8(bytes) {
                        Ok(_) if matches!(bytes, [0xc2, 0x80..=0x9f]) => {
                            self.control(bytes[1], emit);
                        }
                        Ok(_) => self.text(bytes, emit),
                        Err(_) => self.text(b"?", emit),
                    }
                }
                return;
            }
            self.utf8_len = 0;
            self.text(b"?", emit);
        }

        match byte {
            0x00..=0x1f | 0x7f..=0x9f => self.control(byte, emit),
            b' '..=b'~' => self.ascii(byte, emit),
            0xc2..=0xf4 => {
                self.utf8[0] = byte;
                self.utf8_len = 1;
                self.utf8_width = match byte {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
            }
            _ => self.text(b"?", emit),
        }
    }

    fn text(&mut self, bytes: &[u8], emit: &mut impl FnMut(Token<'_>)) {
        match self.state {
            State::Ground => emit(Token::Text(bytes)),
            State::Osc if !self.string_escape => self.append(bytes),
            State::Escape | State::Csi | State::Osc | State::DiscardString => {}
        }
    }

    fn control(&mut self, byte: u8, emit: &mut impl FnMut(Token<'_>)) {
        match byte {
            0x18 | 0x1a => self.start(State::Ground),
            0x1b => match self.state {
                State::Osc | State::DiscardString => self.string_escape = true,
                _ => self.start(State::Escape),
            },
            0x07 if self.state == State::Osc && !self.string_escape => self.finish_string(emit),
            0x9c if matches!(self.state, State::Osc | State::DiscardString) => {
                self.finish_string(emit);
            }
            // An opaque control string can contain an entire nested control protocol.
            _ if self.state == State::DiscardString => {}
            0x90 | 0x98 | 0x9e | 0x9f => self.start(State::DiscardString),
            0x9b => self.start(State::Csi),
            0x9d => self.start(State::Osc),
            // C0 editing controls still execute within ESC and CSI. Exclude ENQ and
            // flow controls so a Viewer cannot respond or suspend its own terminal.
            0x07..=0x0d if self.state != State::Osc => emit(Token::Text(&[byte])),
            0x8d if self.state == State::Ground => emit(Token::Escape(b"M")),
            _ => {}
        }
    }

    fn ascii(&mut self, byte: u8, emit: &mut impl FnMut(Token<'_>)) {
        match self.state {
            State::Ground => emit(Token::Text(&[byte])),
            State::Escape => self.escape(byte, emit),
            State::Csi => match byte {
                0x40..=0x7e => {
                    self.append(&[byte]);
                    if !self.overflowed {
                        emit(Token::Csi(&self.sequence));
                    }
                    self.start(State::Ground);
                }
                _ => self.append(&[byte]),
            },
            State::Osc if self.string_escape => {
                if byte == b'\\' {
                    self.finish_string(emit);
                } else {
                    // ESC starts a new sequence when it does not terminate the OSC.
                    self.start(State::Escape);
                    self.escape(byte, emit);
                }
            }
            State::Osc => self.append(&[byte]),
            State::DiscardString => {
                if self.string_escape && byte == b'\\' {
                    self.finish_string(emit);
                }
                self.string_escape = false;
            }
        }
    }

    fn escape(&mut self, byte: u8, emit: &mut impl FnMut(Token<'_>)) {
        if self.sequence.is_empty() && !self.overflowed {
            match byte {
                b'[' => return self.start(State::Csi),
                b']' => return self.start(State::Osc),
                b'P' | b'X' | b'^' | b'_' => return self.start(State::DiscardString),
                _ => {}
            }
        }
        self.append(&[byte]);
        if byte >= 0x30 {
            if !self.overflowed {
                emit(Token::Escape(&self.sequence));
            }
            self.start(State::Ground);
        }
    }

    fn finish_string(&mut self, emit: &mut impl FnMut(Token<'_>)) {
        if self.state == State::Osc && !self.overflowed {
            emit(Token::Osc(&self.sequence));
        }
        self.start(State::Ground);
    }

    fn append(&mut self, bytes: &[u8]) {
        if self.sequence.len() + bytes.len() <= MAX_SEQUENCE {
            self.sequence.extend_from_slice(bytes);
        } else {
            self.overflowed = true;
        }
    }

    fn start(&mut self, state: State) {
        self.state = state;
        self.sequence.clear();
        self.overflowed = false;
        self.string_escape = false;
    }
}
