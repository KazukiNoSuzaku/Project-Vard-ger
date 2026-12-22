//! `Key` <-> macOS virtual keycode (`CGKeyCode`) mapping, ANSI layout.
//!
//! Character keys map by US-ANSI position. Typing arbitrary text never goes through
//! this table (it uses the Unicode string path), so non-US layouts only affect
//! character keys inside key combos.

use vardoger_core::{Key, Modifier, NamedKey};

/// `(keycode, needs_shift)` for a key, or `None` if it has no macOS keycode.
pub fn to_keycode(key: Key) -> Option<(u16, bool)> {
    let plain = |c| Some((c, false));
    match key {
        Key::Modifier(m) => plain(match m {
            Modifier::Shift => 56,
            Modifier::Ctrl => 59,
            Modifier::Alt => 58,
            Modifier::Meta => 55,
        }),
        Key::Named(n) => match n {
            NamedKey::Enter => plain(36),
            NamedKey::Escape => plain(53),
            NamedKey::Tab => plain(48),
            NamedKey::Backspace => plain(51),
            NamedKey::Delete => plain(117),
            NamedKey::Space => plain(49),
            NamedKey::Up => plain(126),
            NamedKey::Down => plain(125),
            NamedKey::Left => plain(123),
            NamedKey::Right => plain(124),
            NamedKey::Home => plain(115),
            NamedKey::End => plain(119),
            NamedKey::PageUp => plain(116),
            NamedKey::PageDown => plain(121),
            NamedKey::Insert => plain(114),
            NamedKey::F(n) => FKEYS
                .get(usize::from(n).wrapping_sub(1))
                .copied()
                .flatten()
                .map(|c| (c, false)),
        },
        Key::Char(c) => char_keycode(c),
        Key::Unmapped(code) => plain(code),
    }
}

/// F1..=F20 (macOS has no F21-F24).
const FKEYS: [Option<u16>; 24] = [
    Some(122),
    Some(120),
    Some(99),
    Some(118),
    Some(96),
    Some(97),
    Some(98),
    Some(100),
    Some(101),
    Some(109),
    Some(103),
    Some(111),
    Some(105),
    Some(107),
    Some(113),
    Some(106),
    Some(64),
    Some(79),
    Some(80),
    Some(90),
    None,
    None,
    None,
    None,
];

/// Unshifted character keys by ANSI keycode.
const CHARS: &[(char, u16)] = &[
    ('a', 0),
    ('s', 1),
    ('d', 2),
    ('f', 3),
    ('h', 4),
    ('g', 5),
    ('z', 6),
    ('x', 7),
    ('c', 8),
    ('v', 9),
    ('b', 11),
    ('q', 12),
    ('w', 13),
    ('e', 14),
    ('r', 15),
    ('y', 16),
    ('t', 17),
    ('1', 18),
    ('2', 19),
    ('3', 20),
    ('4', 21),
    ('6', 22),
    ('5', 23),
    ('=', 24),
    ('9', 25),
    ('7', 26),
    ('-', 27),
    ('8', 28),
    ('0', 29),
    (']', 30),
    ('o', 31),
    ('u', 32),
    ('[', 33),
    ('i', 34),
    ('p', 35),
    ('l', 37),
    ('j', 38),
    ('\'', 39),
    ('k', 40),
    (';', 41),
    ('\\', 42),
    (',', 43),
    ('/', 44),
    ('n', 45),
    ('m', 46),
    ('.', 47),
    ('`', 50),
    (' ', 49),
];

/// Shifted characters and the unshifted key that produces them.
const SHIFTED: &[(char, char)] = &[
    ('!', '1'),
    ('@', '2'),
    ('#', '3'),
    ('$', '4'),
    ('%', '5'),
    ('^', '6'),
    ('&', '7'),
    ('*', '8'),
    ('(', '9'),
    (')', '0'),
    ('_', '-'),
    ('+', '='),
    ('{', '['),
    ('}', ']'),
    ('|', '\\'),
    (':', ';'),
    ('"', '\''),
    ('<', ','),
    ('>', '.'),
    ('?', '/'),
    ('~', '`'),
];

fn char_keycode(c: char) -> Option<(u16, bool)> {
    let lower = c.to_ascii_lowercase();
    if let Some(&(_, code)) = CHARS.iter().find(|(ch, _)| *ch == lower) {
        return Some((code, c.is_ascii_uppercase()));
    }
    let &(_, base) = SHIFTED.iter().find(|(ch, _)| *ch == c)?;
    CHARS
        .iter()
        .find(|(ch, _)| *ch == base)
        .map(|&(_, code)| (code, true))
}

/// The modifier a modifier keycode belongs to (left or right variant).
pub fn modifier_for_keycode(code: u16) -> Option<Modifier> {
    Some(match code {
        56 | 60 => Modifier::Shift,
        59 | 62 => Modifier::Ctrl,
        58 | 61 => Modifier::Alt,
        55 | 54 => Modifier::Meta,
        _ => return None,
    })
}

/// Best-effort reverse mapping for observed key events.
pub fn from_keycode(code: u16) -> Key {
    if let Some(m) = modifier_for_keycode(code) {
        return Key::Modifier(m);
    }
    let named = match code {
        36 | 76 => Some(NamedKey::Enter),
        53 => Some(NamedKey::Escape),
        48 => Some(NamedKey::Tab),
        51 => Some(NamedKey::Backspace),
        117 => Some(NamedKey::Delete),
        49 => Some(NamedKey::Space),
        126 => Some(NamedKey::Up),
        125 => Some(NamedKey::Down),
        123 => Some(NamedKey::Left),
        124 => Some(NamedKey::Right),
        115 => Some(NamedKey::Home),
        119 => Some(NamedKey::End),
        116 => Some(NamedKey::PageUp),
        121 => Some(NamedKey::PageDown),
        114 => Some(NamedKey::Insert),
        _ => None,
    };
    if let Some(n) = named {
        return Key::Named(n);
    }
    if let Some(i) = FKEYS.iter().position(|c| *c == Some(code)) {
        // i < 24, so this fits in a u8.
        return Key::Named(NamedKey::F(u8::try_from(i + 1).unwrap_or(0)));
    }
    if let Some(&(c, _)) = CHARS.iter().find(|(_, k)| *k == code) {
        return if c == ' ' {
            Key::Named(NamedKey::Space)
        } else {
            Key::Char(c)
        };
    }
    Key::Unmapped(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_and_modifiers() {
        assert_eq!(to_keycode(Key::escape()), Some((53, false)));
        assert_eq!(from_keycode(53), Key::escape());
        for (l, r, m) in [
            (56, 60, Modifier::Shift),
            (59, 62, Modifier::Ctrl),
            (58, 61, Modifier::Alt),
            (55, 54, Modifier::Meta),
        ] {
            assert_eq!(from_keycode(l), Key::Modifier(m));
            assert_eq!(from_keycode(r), Key::Modifier(m));
            assert_eq!(to_keycode(Key::Modifier(m)), Some((l, false)));
        }
    }

    #[test]
    fn characters_and_shifted_symbols() {
        assert_eq!(to_keycode(Key::Char('t')), Some((17, false)));
        assert_eq!(to_keycode(Key::Char('T')), Some((17, true)));
        assert_eq!(to_keycode(Key::Char('+')), Some((24, true)));
        assert_eq!(to_keycode(Key::Char('?')), Some((44, true)));
        assert_eq!(to_keycode(Key::Char('é')), None);
    }

    #[test]
    fn function_keys() {
        assert_eq!(to_keycode(Key::Named(NamedKey::F(1))), Some((122, false)));
        assert_eq!(to_keycode(Key::Named(NamedKey::F(20))), Some((90, false)));
        assert_eq!(to_keycode(Key::Named(NamedKey::F(21))), None);
        assert_eq!(from_keycode(111), Key::Named(NamedKey::F(12)));
    }

    #[test]
    fn round_trips_every_mapped_key() {
        for code in 0u16..128 {
            let key = from_keycode(code);
            if let Key::Unmapped(c) = key {
                assert_eq!(c, code);
                continue;
            }
            let (back, _) = to_keycode(key).unwrap();
            // Keypad Enter (76) maps to Enter, whose canonical code is 36; right-side
            // modifiers map to the left-side code.
            if !matches!(code, 76 | 54 | 60 | 61 | 62) {
                assert_eq!(back, code, "{key:?}");
            }
        }
    }
}
