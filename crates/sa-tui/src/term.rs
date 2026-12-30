//! the client's side of a daemon terminal: the byte stream parsed into a screen, and the
//! keystrokes encoded back into the bytes a shell expects.
//!
//! the daemon owns the pty and the process; the client owns nothing but the screen. what
//! arrives is the raw output a local terminal would see, so the parser here is the same one
//! that would draw it, and what is sent back is the raw input a terminal would type.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::num::NonZeroU16;

/// a size the parser accepts: a terminal is never zero cells wide.
const fn cells(n: u16) -> NonZeroU16 {
    match NonZeroU16::new(n) {
        Some(cells) => cells,
        None => NonZeroU16::MIN,
    }
}

/// the daemon's terminal, as this client draws it.
pub struct TermView {
    /// the daemon's id for the shell.
    pub id: String,
    /// the screen the byte stream is parsed into. the parser is the one place a terminal's
    /// escape sequences become cells, so nothing else here reads them.
    parser: vt100::Parser,
    /// the size the parser and the daemon's pty agree on.
    cols: u16,
    rows: u16,
}

impl TermView {
    /// a view of the terminal `id`, sized `cols` by `rows`.
    #[must_use]
    pub fn new(id: impl Into<String>, cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            id: id.into(),
            parser: vt100::Parser::new(cells(rows), cells(cols), 0),
            cols,
            rows,
        }
    }

    /// feeds the daemon's output into the screen.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    /// the cells to draw.
    #[must_use]
    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// the size the screen is parsed at.
    #[must_use]
    pub const fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// adopts a new size for the screen, returning whether it changed. the caller tells the
    /// daemon, which resizes the pty, so the shell and the screen never disagree.
    pub fn resize(&mut self, cols: u16, rows: u16) -> bool {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return false;
        }
        self.cols = cols;
        self.rows = rows;
        self.parser.screen_mut().set_size(cells(rows), cells(cols));
        true
    }
}

/// the bytes a keystroke sends to the shell, or `None` for a key that sends nothing.
///
/// this is the terminal's input encoding, not the composer's: a printable character is its
/// own bytes, and the keys that have no character are the escape sequences every terminal
/// sends for them.
#[must_use]
pub fn encode_key(key: &KeyEvent) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut bytes = match key.code {
        KeyCode::Char(c) if ctrl => control(c)?,
        KeyCode::Char(c) => {
            let mut buf = [0u8; 4];
            c.encode_utf8(&mut buf).as_bytes().to_vec()
        }
        KeyCode::Enter => b"\r".to_vec(),
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace => b"\x7f".to_vec(),
        KeyCode::Esc => b"\x1b".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::F(n) => function(n),
        _ => return None,
    };
    if alt && bytes.first().is_some_and(|byte| *byte != 0x1b) {
        let mut escaped = vec![0x1b];
        escaped.append(&mut bytes);
        bytes = escaped;
    }
    Some(bytes)
}

/// the control code for a letter, or `None` when the character has no control form.
fn control(c: char) -> Option<Vec<u8>> {
    let code = match c {
        'a'..='z' => (c as u8).saturating_sub(b'a').saturating_add(1),
        'A'..='Z' => (c as u8).saturating_sub(b'A').saturating_add(1),
        '[' => 0x1b,
        '\\' => 0x1c,
        ']' => 0x1d,
        '^' => 0x1e,
        '_' => 0x1f,
        '@' => 0,
        _ => return None,
    };
    Some(vec![code])
}

/// the escape sequence for a function key.
fn function(n: u8) -> Vec<u8> {
    match n {
        1 => b"\x1bOP".to_vec(),
        2 => b"\x1bOQ".to_vec(),
        3 => b"\x1bOR".to_vec(),
        4 => b"\x1bOS".to_vec(),
        5 => b"\x1b[15~".to_vec(),
        6 => b"\x1b[17~".to_vec(),
        7 => b"\x1b[18~".to_vec(),
        8 => b"\x1b[19~".to_vec(),
        9 => b"\x1b[20~".to_vec(),
        10 => b"\x1b[21~".to_vec(),
        11 => b"\x1b[23~".to_vec(),
        12 => b"\x1b[24~".to_vec(),
        _ => b"\x1b[~".to_vec(),
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn a_printable_character_is_its_own_bytes() {
        let bytes = encode_key(&key(KeyCode::Char('a'), KeyModifiers::NONE)).expect("bytes");
        assert_eq!(bytes, b"a");
    }

    #[test]
    fn enter_sends_a_carriage_return() {
        let bytes = encode_key(&key(KeyCode::Enter, KeyModifiers::NONE)).expect("bytes");
        assert_eq!(bytes, b"\r", "a shell reads enter as cr, not lf");
    }

    #[test]
    fn ctrl_c_is_the_interrupt_byte() {
        let bytes = encode_key(&key(KeyCode::Char('c'), KeyModifiers::CONTROL)).expect("bytes");
        assert_eq!(bytes, vec![0x03]);
    }

    #[test]
    fn an_arrow_is_its_escape_sequence() {
        let bytes = encode_key(&key(KeyCode::Up, KeyModifiers::NONE)).expect("bytes");
        assert_eq!(bytes, b"\x1b[A");
    }

    #[test]
    fn the_screen_is_parsed_from_the_byte_stream() {
        let mut view = TermView::new("term-1", 20, 3);
        view.feed(b"hello\r\nworld");
        assert!(view.screen().contents().contains("hello"));
        assert!(view.screen().contents().contains("world"));
        assert_eq!(view.screen().cursor_position(), (1, 5), "the cursor moved");
    }

    #[test]
    fn a_resize_is_reported_once() {
        let mut view = TermView::new("term-1", 20, 3);
        assert!(!view.resize(20, 3), "the same size is not a change");
        assert!(view.resize(40, 10));
        assert_eq!(view.size(), (40, 10));
    }
}
