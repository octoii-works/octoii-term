//! Bounded framing for the renderer and the untrusted Viewer byte stream.

use memchr::memchr3;

const MAX_SEQUENCE: usize = 16 * 1024;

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
    EscapeEntry,
    Escape,
    Csi,
    Osc,
    OscEscape,
    DcsPrefix,
    Opaque,
    OpaqueEscape,
    Passthrough,
    PassthroughEscape,
}

impl State {
    const ALL: [Self; 11] = [
        Self::Ground,
        Self::EscapeEntry,
        Self::Escape,
        Self::Csi,
        Self::Osc,
        Self::OscEscape,
        Self::DcsPrefix,
        Self::Opaque,
        Self::OpaqueEscape,
        Self::Passthrough,
        Self::PassthroughEscape,
    ];

    const fn is_opaque(self) -> bool {
        matches!(
            self,
            Self::DcsPrefix
                | Self::Opaque
                | Self::OpaqueEscape
                | Self::Passthrough
                | Self::PassthroughEscape
        )
    }

    const fn is_osc(self) -> bool {
        matches!(self, Self::Osc | Self::OscEscape)
    }
}

#[derive(Clone, Copy)]
enum Action {
    Ignore,
    Text,
    InvalidUtf8,
    StartUtf8(u8),
    ReverseIndex,
    Start(State),
    Continue(State),
    Append(State),
    FinishEscape,
    FinishCsi,
    FinishString,
    EscapeFromOsc,
    CheckDcsPrefix,
}

const TABLE: [[Action; 256]; State::ALL.len()] = make_table();

const fn make_table() -> [[Action; 256]; State::ALL.len()] {
    let mut table = [[Action::Ignore; 256]; State::ALL.len()];
    let mut state = 0;
    while state < State::ALL.len() {
        let mut byte = 0;
        while byte < 256 {
            table[state][byte] = transition(State::ALL[state], byte as u8);
            byte += 1;
        }
        state += 1;
    }
    table
}

const fn transition(state: State, byte: u8) -> Action {
    use Action::*;
    use State::*;

    if matches!(byte, 0x18 | 0x1a) && !matches!(state, Passthrough | PassthroughEscape) {
        return Start(Ground);
    }
    let width = utf8_width(byte);
    if width != 0 {
        return StartUtf8(width as u8);
    }
    if state.is_opaque() {
        return opaque_transition(state, byte);
    }
    if state.is_osc() {
        return match (state, byte) {
            (_, 0x07 | 0x9c) | (OscEscape, b'\\') => FinishString,
            (OscEscape, 0x1b) => Append(OscEscape),
            (Osc, 0x1b) => Continue(OscEscape),
            (OscEscape, b' '..=b'~') => EscapeFromOsc,
            // Preserve controls for length accounting and field validation.
            _ => Append(Osc),
        };
    }

    match byte {
        0x1b => Start(EscapeEntry),
        0x90 => Start(Opaque),
        0x98 | 0x9e | 0x9f => Start(Opaque),
        0x9b => Start(Csi),
        0x9d => Start(Osc),
        0x8d if matches!(state, Ground) => ReverseIndex,
        0x07..=0x0d => Text,
        b' '..=b'~' => match (state, byte) {
            (Ground, _) => Text,
            (EscapeEntry, b'[') => Start(Csi),
            (EscapeEntry, b']') => Start(Osc),
            (EscapeEntry, b'P') => Start(DcsPrefix),
            (EscapeEntry, b'X' | b'^' | b'_') => Start(Opaque),
            (EscapeEntry | Escape, b'0'..=b'~') => FinishEscape,
            (EscapeEntry | Escape, _) => Append(Escape),
            (Csi, 0x40..=0x7e) => FinishCsi,
            (Csi, _) => Append(Csi),
            _ => Ignore,
        },
        0xa0..=0xff => InvalidUtf8,
        _ => Ignore,
    }
}

const fn opaque_transition(state: State, byte: u8) -> Action {
    use Action::*;
    use State::*;

    match (state, byte) {
        // The multiplexer frames passthrough with a single ESC followed by a backslash.
        // CAN, SUB, C1 ST and paired ESC bytes belong to its opaque payload.
        (Passthrough | PassthroughEscape, 0x9c) => Continue(Passthrough),
        (_, 0x9c) | (OpaqueEscape | PassthroughEscape, b'\\') => FinishString,
        (PassthroughEscape, 0x1b) => Continue(Passthrough),
        (Passthrough, 0x1b) => Continue(PassthroughEscape),
        (_, 0x1b) => Continue(OpaqueEscape),
        (PassthroughEscape, _) => Continue(Passthrough),
        (OpaqueEscape, _) => Continue(Opaque),
        (DcsPrefix, _) => CheckDcsPrefix,
        _ => Ignore,
    }
}

#[derive(Default)]
pub(super) struct Framer {
    state: State,
    sequence: Vec<u8>,
    overflowed: bool,
    dcs_prefix_len: usize,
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
            if self.utf8_len == 0 {
                match self.state {
                    State::Ground if display_ascii(byte) || utf8_width(byte) != 0 => {
                        let end = display_prefix(input);
                        if end != 0 {
                            emit(Token::Text(&input[..end]));
                            input = &input[end..];
                            continue;
                        }
                    }
                    State::Osc | State::Opaque | State::Passthrough if printable_ascii(byte) => {
                        let delimiter =
                            memchr3(b'\x1b', b'\x07', b'\x9c', input).unwrap_or(input.len());
                        let end = ascii_prefix(&input[..delimiter], AsciiRun::Printable);
                        if self.state == State::Osc {
                            self.append(&input[..end]);
                        }
                        input = &input[end..];
                        continue;
                    }
                    _ => {}
                }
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
                    if self.state.is_osc() && bytes != b"\xc2\x9c" {
                        self.text(bytes, emit);
                    } else {
                        match str::from_utf8(bytes) {
                            Ok(_) if matches!(bytes, [0xc2, 0x80..=0x9f]) => {
                                self.dispatch(bytes[1], emit);
                            }
                            Ok(_) => self.text(bytes, emit),
                            Err(_) => self.text(b"?", emit),
                        }
                    }
                }
                return;
            }
            let len = std::mem::take(&mut self.utf8_len);
            let utf8 = self.utf8;
            let bytes = if self.state.is_osc() {
                &utf8[..len]
            } else {
                b"?"
            };
            self.text(bytes, emit);
        }

        self.dispatch(byte, emit);
    }

    fn dispatch(&mut self, byte: u8, emit: &mut impl FnMut(Token<'_>)) {
        use Action::*;
        match TABLE[self.state as usize][byte as usize] {
            Ignore => {}
            Text => emit(Token::Text(&[byte])),
            InvalidUtf8 => self.text(b"?", emit),
            StartUtf8(width) => {
                self.utf8[0] = byte;
                self.utf8_len = 1;
                self.utf8_width = usize::from(width);
            }
            ReverseIndex => emit(Token::Escape(b"M")),
            Start(state) => self.start(state),
            Continue(state) => self.state = state,
            Append(state) => {
                if self.state == State::OscEscape && state == State::Osc {
                    self.append(b"\x1b");
                }
                self.append(&[byte]);
                self.state = state;
            }
            FinishEscape | FinishCsi => {
                self.append(&[byte]);
                if !self.overflowed {
                    if self.state == State::Csi {
                        emit(Token::Csi(&self.sequence));
                    } else {
                        emit(Token::Escape(&self.sequence));
                    }
                }
                self.start(State::Ground);
            }
            FinishString => {
                if self.state.is_osc() {
                    if self.state == State::OscEscape && byte != b'\\' {
                        self.append(b"\x1b");
                    }
                    if !self.overflowed {
                        emit(Token::Osc(&self.sequence));
                    }
                }
                self.start(State::Ground);
            }
            EscapeFromOsc if self.overflowed => self.state = State::Osc,
            EscapeFromOsc => {
                self.start(State::EscapeEntry);
                self.dispatch(byte, emit);
            }
            CheckDcsPrefix => self.check_dcs_prefix(byte),
        }
    }

    fn check_dcs_prefix(&mut self, byte: u8) {
        const PREFIX: &[u8] = b"tmux;";
        if byte != PREFIX[self.dcs_prefix_len] {
            self.state = State::Opaque;
            return;
        }
        self.dcs_prefix_len += 1;
        if self.dcs_prefix_len == PREFIX.len() {
            self.state = State::Passthrough;
        }
    }

    fn text(&mut self, bytes: &[u8], emit: &mut impl FnMut(Token<'_>)) {
        match self.state {
            State::Ground => emit(Token::Text(bytes)),
            State::Osc => self.append(bytes),
            State::OscEscape => {
                self.append(b"\x1b");
                self.append(bytes);
                self.state = State::Osc;
            }
            State::DcsPrefix | State::OpaqueEscape => self.state = State::Opaque,
            State::PassthroughEscape => self.state = State::Passthrough,
            _ => {}
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if self.overflowed {
            return;
        }
        if bytes.len() <= MAX_SEQUENCE - self.sequence.len() {
            self.sequence.extend_from_slice(bytes);
        } else {
            self.overflowed = true;
        }
    }

    fn start(&mut self, state: State) {
        self.state = state;
        self.sequence.clear();
        self.overflowed = false;
        self.dcs_prefix_len = 0;
    }
}

const fn utf8_width(byte: u8) -> usize {
    match byte {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    }
}

fn display_prefix(input: &[u8]) -> usize {
    let mut end = 0;
    loop {
        end += ascii_prefix(&input[end..], AsciiRun::Display);
        let rest = &input[end..];
        let Some(&first) = rest.first() else {
            return end;
        };
        let width = utf8_width(first);
        let Some(utf8) = rest.get(..width).filter(|bytes| !bytes.is_empty()) else {
            return end;
        };
        if matches!(utf8, [0xc2, 0x80..=0x9f]) || str::from_utf8(utf8).is_err() {
            return end;
        }
        end += width;
    }
}

#[derive(Clone, Copy)]
enum AsciiRun {
    Printable,
    Display,
}

fn printable_ascii(byte: u8) -> bool {
    matches!(byte, b' '..=b'~')
}

fn display_ascii(byte: u8) -> bool {
    printable_ascii(byte) || matches!(byte, 0x07..=0x0d)
}

fn ascii_prefix(input: &[u8], run: AsciiRun) -> usize {
    const HIGH: u64 = u64::from_le_bytes([0x80; 8]);
    const SPACE: u64 = u64::from_le_bytes([b' '; 8]);
    const DEL: u64 = u64::from_le_bytes([0x7f; 8]);
    const FIRST_EDIT: u64 = u64::from_le_bytes([0x07; 8]);
    const AFTER_EDIT: u64 = u64::from_le_bytes([0x0e; 8]);

    let (words, tail) = input.as_chunks::<8>();
    for (index, bytes) in words.iter().enumerate() {
        let word = u64::from_le_bytes(*bytes);
        // Setting each byte's high bit prevents subtraction borrowing across lanes.
        // A lane keeps that bit when its lower seven bits meet a bound.
        let lanes = word | HIGH;
        let print = lanes.wrapping_sub(SPACE) & !lanes.wrapping_sub(DEL);
        let allowed = match run {
            AsciiRun::Printable => print,
            AsciiRun::Display => {
                print | (lanes.wrapping_sub(FIRST_EDIT) & !lanes.wrapping_sub(AFTER_EDIT))
            }
        };
        let stop = HIGH & (word | !allowed);
        if stop != 0 {
            return index * 8 + stop.trailing_zeros() as usize / 8;
        }
    }
    let allowed = match run {
        AsciiRun::Printable => printable_ascii,
        AsciiRun::Display => display_ascii,
    };
    input.len() - tail.len()
        + tail
            .iter()
            .position(|&byte| !allowed(byte))
            .unwrap_or(tail.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Eq, PartialEq)]
    enum OwnedToken {
        Text(Vec<u8>),
        Escape(Vec<u8>),
        Csi(Vec<u8>),
        Osc(Vec<u8>),
    }

    fn push(tokens: &mut Vec<OwnedToken>, token: Token<'_>) {
        if let Token::Text(bytes) = token {
            if let Some(OwnedToken::Text(text)) = tokens.last_mut() {
                text.extend_from_slice(bytes);
            } else {
                tokens.push(OwnedToken::Text(bytes.into()));
            }
            return;
        }
        tokens.push(match token {
            Token::Escape(bytes) => OwnedToken::Escape(bytes.into()),
            Token::Csi(bytes) => OwnedToken::Csi(bytes.into()),
            Token::Osc(bytes) => OwnedToken::Osc(bytes.into()),
            Token::Text(_) => unreachable!(),
        });
    }

    #[test]
    fn word_scan_matches_the_scalar_predicate_at_each_byte_position() {
        for byte in 0..=u8::MAX {
            for position in 0..23 {
                let mut input = [b'x'; 23];
                input[position] = byte;
                for (run, allowed) in [
                    (AsciiRun::Printable, printable_ascii(byte)),
                    (AsciiRun::Display, display_ascii(byte)),
                ] {
                    let end = if allowed { input.len() } else { position };
                    assert_eq!(ascii_prefix(&input, run), end, "byte {byte} at {position}");
                }
            }
        }
    }

    #[test]
    fn fast_and_single_byte_framing_agree_at_every_cut() {
        let input = [
            b"long printable run repeated here\r\n".as_slice(),
            "é界🧪again\t".as_bytes(),
            b"\x1b[31mred\x1b[0m\x1b]7501;idle;note\x1b\\",
            b"\xc2\x9d52;c;opaque\xc2\x9cafter\xc0\xe7\x9b6n",
            b"\x1bPtmux;\x1b\x1b]52;c;nested\x1b\x1b\\more\x1b\\tail",
            b"\x1b]unclosed\xe7\x95",
        ]
        .concat();
        let mut scalar = Framer::default();
        let mut prefix_ground = vec![true];
        let mut expected = Vec::new();
        for &byte in &input {
            scalar.advance_byte(byte, &mut |token| push(&mut expected, token));
            prefix_ground.push(scalar.at_ground());
        }

        for split in 0..=input.len() {
            let mut actual = Vec::new();
            let mut framer = Framer::default();
            framer.advance(&input[..split], |token| push(&mut actual, token));
            assert_eq!(framer.at_ground(), prefix_ground[split], "cut {split}");
            framer.advance(&input[split..], |token| push(&mut actual, token));
            assert_eq!(framer.at_ground(), scalar.at_ground());
            assert_eq!(actual, expected, "cut {split}");
        }
    }

    #[test]
    fn nested_passthrough_st_is_opaque_and_overlong_osc_stays_discarded() {
        let mut framer = Framer::default();
        let mut tokens = Vec::new();
        for part in [
            b"begin\x1bPtm".as_slice(),
            b"ux;\x1b\x1b]52;c;inner\x1b",
            b"\x1b\\\x9c\xc2\x9c\x18\x1a\x1b\x1b[6ninner-text",
        ] {
            framer.advance(part, |token| push(&mut tokens, token));
            assert!(!framer.at_ground());
        }
        framer.advance(b"\x1b\\end\x1b]52;c;", |token| push(&mut tokens, token));
        framer.advance(&[b'X'; MAX_SEQUENCE + 1], |token| push(&mut tokens, token));
        framer.advance(b"\x1b[6nopaque\x9b6n", |token| push(&mut tokens, token));
        assert!(!framer.at_ground());
        framer.advance(b"\xc2\x9cvisible", |token| push(&mut tokens, token));
        assert!(framer.at_ground());
        assert_eq!(tokens, [OwnedToken::Text(b"beginendvisible".to_vec())]);
    }

    #[test]
    fn utf8_and_editing_runs_borrow_the_input_slice() {
        let input = "héllo\r\n終端🧪".as_bytes();
        let mut framer = Framer::default();
        let mut count = 0;
        framer.advance(input, |token| {
            let Token::Text(bytes) = token else {
                panic!("unexpected control token");
            };
            assert!(std::ptr::eq(bytes, input));
            count += 1;
        });
        assert_eq!(count, 1);
        assert!(framer.at_ground());
    }
}
