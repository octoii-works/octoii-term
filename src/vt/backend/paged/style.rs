use std::io::Write as _;

use crate::vt::Color;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Style {
    pub(super) fg: Color,
    pub(super) bg: Color,
    flags: u8,
}

const BOLD: u8 = 1;
const DIM: u8 = 2;
const ITALIC: u8 = 4;
const UNDERLINE: u8 = 8;
const INVERSE: u8 = 16;

impl Style {
    pub(super) fn apply(&mut self, bytes: &[u8]) {
        let mut fields = bytes.split(|b| *b == b';');
        while let Some(field) = fields.next() {
            let mut parts = field.split(|b| *b == b':');
            let code = number(parts.next().unwrap_or_default()).unwrap_or(0);
            match code {
                0 => *self = Self::default(),
                1 => self.flags = self.flags & !DIM | BOLD,
                2 => self.flags = self.flags & !BOLD | DIM,
                3 => self.flags |= ITALIC,
                4 => self.flags |= UNDERLINE,
                7 => self.flags |= INVERSE,
                21 | 22 => self.flags &= !(BOLD | DIM),
                23 => self.flags &= !ITALIC,
                24 => self.flags &= !UNDERLINE,
                27 => self.flags &= !INVERSE,
                30..=37 => self.fg = Color::Idx((code - 30) as u8),
                39 => self.fg = Color::Default,
                40..=47 => self.bg = Color::Idx((code - 40) as u8),
                49 => self.bg = Color::Default,
                90..=97 => self.fg = Color::Idx((code - 90 + 8) as u8),
                100..=107 => self.bg = Color::Idx((code - 100 + 8) as u8),
                38 | 48 => {
                    let color = match parts.next() {
                        Some(kind) => colon_color(kind, parts),
                        None => semicolon_color(&mut fields),
                    };
                    if let Some(color) = color {
                        if code == 38 {
                            self.fg = color;
                        } else {
                            self.bg = color;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn bold(self) -> bool {
        self.flags & BOLD != 0
    }
    pub(super) fn dim(self) -> bool {
        self.flags & DIM != 0
    }
    pub(super) fn italic(self) -> bool {
        self.flags & ITALIC != 0
    }
    pub(super) fn underline(self) -> bool {
        self.flags & UNDERLINE != 0
    }
    pub(super) fn inverse(self) -> bool {
        self.flags & INVERSE != 0
    }

    pub(super) fn key(self) -> u64 {
        fn color(color: Color) -> u64 {
            match color {
                Color::Default => 0,
                Color::Idx(i) => u64::from(i) + 1,
                Color::Rgb(r, g, b) => {
                    (1 << 24) | (u64::from(r) << 16) | (u64::from(g) << 8) | u64::from(b)
                }
            }
        }
        color(self.fg) | (color(self.bg) << 25) | (u64::from(self.flags) << 50)
    }

    pub(super) fn format(self, output: &mut Vec<u8>) {
        output.extend_from_slice(b"\x1b[0");
        color_ansi(output, self.fg, 38);
        color_ansi(output, self.bg, 48);
        for (flag, param) in [
            (BOLD, b'1'),
            (DIM, b'2'),
            (ITALIC, b'3'),
            (UNDERLINE, b'4'),
            (INVERSE, b'7'),
        ] {
            if self.flags & flag != 0 {
                output.extend_from_slice(&[b';', param]);
            }
        }
        output.push(b'm');
    }
}

pub(super) fn number(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0_u16, |n, &b| {
        b.is_ascii_digit()
            .then(|| n.saturating_mul(10).saturating_add(u16::from(b - b'0')))
    })
}

fn component(bytes: &[u8]) -> Option<u8> {
    u8::try_from(number(bytes)?).ok()
}

fn semicolon_color<'a>(fields: &mut impl Iterator<Item = &'a [u8]>) -> Option<Color> {
    match fields.next()? {
        b"5" => Some(Color::Idx(component(fields.next()?)?)),
        b"2" => {
            let (r, g, b) = (fields.next(), fields.next(), fields.next());
            Some(Color::Rgb(component(r?)?, component(g?)?, component(b?)?))
        }
        _ => None,
    }
}

fn colon_color<'a>(kind: &[u8], mut fields: impl Iterator<Item = &'a [u8]>) -> Option<Color> {
    match kind {
        b"5" => Some(Color::Idx(component(fields.next()?)?)),
        b"2" => {
            let mut channels = [[].as_slice(); 4];
            let mut count = 0;
            for field in fields.take(4) {
                channels[count] = field;
                count += 1;
            }
            let start = match count {
                3 => 0,
                4 if matches!(channels[0], b"" | b"0") => 1,
                _ => return None,
            };
            Some(Color::Rgb(
                component(channels[start])?,
                component(channels[start + 1])?,
                component(channels[start + 2])?,
            ))
        }
        _ => None,
    }
}

fn color_ansi(output: &mut Vec<u8>, color: Color, code: u8) {
    match color {
        Color::Default => {}
        Color::Idx(index) => write!(output, ";{code};5;{index}").expect("Vec write"),
        Color::Rgb(red, green, blue) => {
            write!(output, ";{code};2;{red};{green};{blue}").expect("Vec write")
        }
    }
}
