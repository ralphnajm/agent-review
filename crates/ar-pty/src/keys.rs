//! What a key pressed in a terminal sends to the program in it, as xterm
//! sends it: text as typed, Ctrl+letter as a control character, Alt as an
//! escape before the key, and the arrows, Home, End, Page Up, Page Down and
//! function keys as escape sequences (with their modifiers in them, and the
//! arrows in application cursor mode as `ESC O`).
//!
//! Keys are named as GPUI names them (`enter`, `pageup`, `f5`, `a`).

/// The modifiers held with a key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    /// ⌘ or the Windows key: never the terminal's, the app's shortcuts.
    pub platform: bool,
}

impl Modifiers {
    /// The modifier parameter of a CSI sequence (`ESC [ 1 ; m A`): 1 plus
    /// Shift 1, Alt 2, Ctrl 4; `None` without any.
    fn parameter(self) -> Option<u8> {
        let value = u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.control);
        (value > 0).then_some(value + 1)
    }
}

/// What pressing `key` (with `typed`, the text it types, if any) with
/// `modifiers` sends; `None` for a key the terminal leaves to the app.
/// `app_cursor` is whether the program asked for application cursor keys.
pub fn bytes(key: &str, typed: Option<&str>, modifiers: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    if modifiers.platform {
        return None;
    }
    let escaped = |bytes: &[u8]| {
        let mut sent = Vec::with_capacity(bytes.len() + 1);
        if modifiers.alt {
            sent.push(0x1b);
        }
        sent.extend_from_slice(bytes);
        sent
    };
    let simple = match key {
        "enter" => Some(escaped(b"\r")),
        "escape" => Some(escaped(b"\x1b")),
        "tab" if modifiers.shift => Some(b"\x1b[Z".to_vec()),
        "tab" => Some(escaped(b"\t")),
        "backspace" if modifiers.control => Some(escaped(b"\x08")),
        "backspace" => Some(escaped(b"\x7f")),
        "space" if modifiers.control => Some(escaped(b"\0")),
        _ => None,
    };
    if simple.is_some() {
        return simple;
    }
    if let Some(sequence) = sequence(key, modifiers, app_cursor) {
        return Some(sequence);
    }
    if modifiers.control {
        let mut chars = key.chars();
        let (Some(ch), None) = (chars.next(), chars.next()) else { return None };
        return control(ch).map(|byte| escaped(&[byte]));
    }
    if modifiers.alt {
        // The key itself, rather than what the layout makes of Alt with it.
        let ch = if key == "space" { " ".to_owned() } else { key.to_owned() };
        if ch.chars().count() != 1 {
            return None;
        }
        let ch = if modifiers.shift { ch.to_uppercase() } else { ch };
        return Some(escaped(ch.as_bytes()));
    }
    let text = typed.or((key == "space").then_some(" "))?;
    Some(text.as_bytes().to_vec())
}

/// The escape sequence of a cursor, editing or function key.
fn sequence(key: &str, modifiers: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    // Keys ending in a letter: `ESC [ A`, `ESC O A`, or `ESC [ 1 ; m A`.
    let letter = match key {
        "up" => Some('A'),
        "down" => Some('B'),
        "right" => Some('C'),
        "left" => Some('D'),
        "home" => Some('H'),
        "end" => Some('F'),
        "f1" => Some('P'),
        "f2" => Some('Q'),
        "f3" => Some('R'),
        "f4" => Some('S'),
        _ => None,
    };
    if let Some(letter) = letter {
        let function = key.starts_with('f') && key.len() == 2;
        return Some(
            match modifiers.parameter() {
                Some(parameter) => format!("\x1b[1;{parameter}{letter}"),
                None if function || app_cursor => format!("\x1bO{letter}"),
                None => format!("\x1b[{letter}"),
            }
            .into_bytes(),
        );
    }
    // Keys ending in a tilde: `ESC [ n ~` or `ESC [ n ; m ~`.
    let number = match key {
        "insert" => 2,
        "delete" => 3,
        "pageup" => 5,
        "pagedown" => 6,
        "f5" => 15,
        "f6" => 17,
        "f7" => 18,
        "f8" => 19,
        "f9" => 20,
        "f10" => 21,
        "f11" => 23,
        "f12" => 24,
        _ => return None,
    };
    Some(
        match modifiers.parameter() {
            Some(parameter) => format!("\x1b[{number};{parameter}~"),
            None => format!("\x1b[{number}~"),
        }
        .into_bytes(),
    )
}

/// The control character Ctrl+`ch` types, as xterm has them.
fn control(ch: char) -> Option<u8> {
    let ch = ch.to_ascii_lowercase();
    Some(match ch {
        'a'..='z' => ch as u8 - b'a' + 1,
        '@' | '2' | ' ' => 0,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' | '~' | '`' => 0x1e,
        '_' | '-' | '/' | '7' => 0x1f,
        '8' | '?' => 0x7f,
        _ => return None,
    })
}

/// What pasting `text` sends: in brackets, when the program asked for them
/// (so a shell doesn't run the lines as they come), without escapes that
/// would end them early; line ends as Enter.
pub fn paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        let inner = text.replace(['\x1b', '\u{9b}'], "");
        format!("\x1b[200~{inner}\x1b[201~").into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(control: bool, alt: bool, shift: bool) -> Modifiers {
        Modifiers { control, alt, shift, platform: false }
    }

    fn sent(key: &str, typed: Option<&str>, modifiers: Modifiers) -> Option<String> {
        bytes(key, typed, modifiers, false).map(|bytes| String::from_utf8(bytes).unwrap())
    }

    #[test]
    fn text_goes_as_typed() {
        let none = Modifiers::default();
        assert_eq!(sent("a", Some("a"), none).as_deref(), Some("a"));
        assert_eq!(sent("a", Some("A"), with(false, false, true)).as_deref(), Some("A"));
        assert_eq!(sent("space", Some(" "), none).as_deref(), Some(" "));
        assert_eq!(sent("enter", None, none).as_deref(), Some("\r"));
        assert_eq!(sent("backspace", None, none).as_deref(), Some("\x7f"));
        assert_eq!(sent("tab", None, with(false, false, true)).as_deref(), Some("\x1b[Z"));
        assert_eq!(sent("shift", None, none), None);
    }

    #[test]
    fn control_and_alt_keys() {
        assert_eq!(sent("c", None, with(true, false, false)).as_deref(), Some("\x03"));
        assert_eq!(sent("l", None, with(true, false, false)).as_deref(), Some("\x0c"));
        assert_eq!(sent("[", None, with(true, false, false)).as_deref(), Some("\x1b"));
        assert_eq!(sent("b", None, with(false, true, false)).as_deref(), Some("\x1bb"));
        assert_eq!(sent("b", None, with(false, true, true)).as_deref(), Some("\x1bB"));
        assert_eq!(sent("c", None, with(true, true, false)).as_deref(), Some("\x1b\x03"));
        // ⌘ is the app's.
        let platform = Modifiers { platform: true, ..Modifiers::default() };
        assert_eq!(sent("c", Some("c"), platform), None);
    }

    #[test]
    fn cursor_and_function_keys() {
        let none = Modifiers::default();
        assert_eq!(sent("up", None, none).as_deref(), Some("\x1b[A"));
        assert_eq!(bytes("up", None, none, true).unwrap(), b"\x1bOA");
        assert_eq!(sent("left", None, with(true, false, false)).as_deref(), Some("\x1b[1;5D"));
        assert_eq!(sent("pageup", None, none).as_deref(), Some("\x1b[5~"));
        assert_eq!(sent("delete", None, with(false, false, true)).as_deref(), Some("\x1b[3;2~"));
        assert_eq!(sent("f1", None, none).as_deref(), Some("\x1bOP"));
        assert_eq!(sent("f5", None, none).as_deref(), Some("\x1b[15~"));
    }

    #[test]
    fn pastes_in_brackets_when_asked() {
        assert_eq!(paste("ls\nrm -rf x\x1b[201~\n", true), b"\x1b[200~ls\nrm -rf x[201~\n\x1b[201~");
        assert_eq!(paste("one\r\ntwo\n", false), b"one\rtwo\r");
    }
}
