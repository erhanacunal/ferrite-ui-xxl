//! Keys as `Ferrite.Input` has them (a key message's arg: a character, or
//! one of `Input.Key*` past Unicode, with the modifier bits above it), and
//! [`Decoder`]: a terminal's bytes (the board's console, a host's stdin)
//! into them: UTF-8, Ctrl+letter, the VT100 / xterm sequences for the
//! arrows, Home, End, Delete, Page Up / Down, Shift+Tab, with modifiers.

pub const BACKSPACE: i32 = 8;
pub const TAB: i32 = 9;
pub const ENTER: i32 = 10;
pub const ESCAPE: i32 = 27;
pub const LEFT: i32 = 0x11_0001;
pub const RIGHT: i32 = 0x11_0002;
pub const HOME: i32 = 0x11_0003;
pub const END: i32 = 0x11_0004;
pub const DELETE: i32 = 0x11_0005;
pub const UP: i32 = 0x11_0006;
pub const DOWN: i32 = 0x11_0007;
pub const PAGE_UP: i32 = 0x11_0008;
pub const PAGE_DOWN: i32 = 0x11_0009;
/// Android's back key (`Input.KeyBack`: `Window.Back`).
pub const BACK: i32 = 0x11_000A;
pub const SHIFT: i32 = 0x40_0000;
pub const CTRL: i32 = 0x80_0000;
pub const ALT: i32 = 0x100_0000;

/// Where a [`Decoder`] is in a sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    /// after ESC
    Escape,
    /// after ESC [ : the parameters so far (two at most), the one being
    /// read
    Csi([u16; 2], usize),
    /// after ESC O
    Ss3,
    /// a UTF-8 character: what is in, how many bytes are still to come
    Utf8(u32, u8),
}

/// A terminal's bytes into keys.
#[derive(Clone, Copy, Debug, Default)]
pub struct Decoder {
    state: State,
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder::default()
    }

    /// The next byte: the keys it ends (none, one, or two: a lone ESC
    /// then the byte after it).
    pub fn feed(&mut self, b: u8, mut out: impl FnMut(i32)) {
        match self.state {
            State::Ground => self.ground(b, &mut out),
            State::Escape => match b {
                b'[' => self.state = State::Csi([0; 2], 0),
                b'O' => self.state = State::Ss3,
                _ => {
                    self.state = State::Ground;
                    out(ESCAPE);
                    self.ground(b, &mut out);
                }
            },
            State::Ss3 => {
                self.state = State::Ground;
                if let Some(k) = final_key(b) {
                    out(k);
                }
            }
            State::Csi(mut p, i) => match b {
                b'0'..=b'9' => {
                    p[i] = p[i].saturating_mul(10).saturating_add(u16::from(b - b'0'));
                    self.state = State::Csi(p, i);
                }
                b';' => self.state = State::Csi(p, 1),
                _ => {
                    self.state = State::Ground;
                    // the modifier parameter: 1 + Shift 1, Alt 2, Ctrl 4
                    let m = if i == 1 { p[1].saturating_sub(1) } else { 0 };
                    let mods = if m & 1 != 0 { SHIFT } else { 0 }
                        | if m & 2 != 0 { ALT } else { 0 }
                        | if m & 4 != 0 { CTRL } else { 0 };
                    let key = match b {
                        b'~' => match p[0] {
                            1 | 7 => Some(HOME),
                            4 | 8 => Some(END),
                            3 => Some(DELETE),
                            5 => Some(PAGE_UP),
                            6 => Some(PAGE_DOWN),
                            _ => None,
                        },
                        b'Z' => Some(TAB | SHIFT),
                        _ => final_key(b),
                    };
                    if let Some(k) = key {
                        out(k | mods);
                    }
                }
            },
            State::Utf8(c, left) => {
                if b & 0xc0 != 0x80 {
                    // broken: start again with this byte
                    self.state = State::Ground;
                    self.ground(b, &mut out);
                    return;
                }
                let c = c << 6 | u32::from(b & 0x3f);
                if left > 1 {
                    self.state = State::Utf8(c, left - 1);
                } else {
                    self.state = State::Ground;
                    if char::from_u32(c).is_some() {
                        out(c as i32);
                    }
                }
            }
        }
    }

    /// No more bytes for now: a lone ESC is the Escape key.
    pub fn flush(&mut self, mut out: impl FnMut(i32)) {
        if self.state == State::Escape {
            out(ESCAPE);
        }
        self.state = State::Ground;
    }

    fn ground(&mut self, b: u8, out: &mut impl FnMut(i32)) {
        match b {
            0x1b => self.state = State::Escape,
            b'\r' | b'\n' => out(ENTER),
            0x08 | 0x7f => out(BACKSPACE),
            b'\t' => out(TAB),
            // Ctrl+A .. Ctrl+Z
            0x01..=0x1a => out(i32::from(b'a' + b - 1) | CTRL),
            0x00..=0x1f => {}
            0x20..=0x7e => out(i32::from(b)),
            0xc2..=0xdf => self.state = State::Utf8(u32::from(b & 0x1f), 1),
            0xe0..=0xef => self.state = State::Utf8(u32::from(b & 0x0f), 2),
            0xf0..=0xf4 => self.state = State::Utf8(u32::from(b & 0x07), 3),
            _ => {}
        }
    }
}

/// A sequence's last byte as the key it names.
fn final_key(b: u8) -> Option<i32> {
    Some(match b {
        b'A' => UP,
        b'B' => DOWN,
        b'C' => RIGHT,
        b'D' => LEFT,
        b'H' => HOME,
        b'F' => END,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn keys(bytes: &[u8]) -> Vec<i32> {
        let mut d = Decoder::new();
        let mut out = Vec::new();
        for &b in bytes {
            d.feed(b, |k| out.push(k));
        }
        d.flush(|k| out.push(k));
        out
    }

    #[test]
    fn decodes() {
        assert_eq!(keys(b"a\r\x7f\t"), [97, ENTER, BACKSPACE, TAB]);
        assert_eq!(keys(b"\x03\x16"), ['c' as i32 | CTRL, 'v' as i32 | CTRL]);
        assert_eq!(
            keys(b"\x1b[A\x1b[D\x1bOH\x1b[3~\x1b[6~"),
            [UP, LEFT, HOME, DELETE, PAGE_DOWN]
        );
        assert_eq!(
            keys(b"\x1b[1;2C\x1b[1;5D\x1b[1;6H\x1b[Z"),
            [RIGHT | SHIFT, LEFT | CTRL, HOME | SHIFT | CTRL, TAB | SHIFT]
        );
        assert_eq!(keys(b"\x1b"), [ESCAPE]);
        assert_eq!(keys(b"\x1bx"), [ESCAPE, 'x' as i32]);
        assert_eq!(
            keys("ğü€😀".as_bytes()),
            ['ğ' as i32, 'ü' as i32, '€' as i32, '😀' as i32]
        );
        assert_eq!(keys(b"\xc4a"), ['a' as i32]);
    }
}
