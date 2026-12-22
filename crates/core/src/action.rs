//! The typed set of desktop actions.
//!
//! Actions serialize as internally tagged JSON so they can travel over MCP and to LLM
//! providers unchanged, e.g. `{"action":"click","at":{"x":10,"y":20}}` or
//! `{"action":"key_combo","combo":"ctrl+shift+t"}`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::geometry::{Point, WindowId};

/// Maximum characters accepted by a single [`Action::Type`].
pub const MAX_TYPE_CHARS: usize = 4_096;

/// Maximum `duration_ms` of a smooth [`Action::Move`].
pub const MAX_MOVE_DURATION_MS: u32 = 10_000;

// serde's `skip_serializing_if` requires a `fn(&T) -> bool` signature.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// Something the agent asks the daemon to do to the desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Click at a point, optionally while holding modifiers (e.g. shift-click).
    Click {
        at: Point,
        #[serde(default)]
        button: MouseButton,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<Modifier>,
    },
    DoubleClick {
        at: Point,
        #[serde(default)]
        button: MouseButton,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<Modifier>,
    },
    /// Move the pointer. With `duration_ms > 0` the pointer travels a straight path
    /// over that time instead of jumping (some UIs need intermediate hover events).
    Move {
        to: Point,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<Modifier>,
        #[serde(default, skip_serializing_if = "is_zero")]
        duration_ms: u32,
    },
    Type {
        text: String,
    },
    KeyCombo {
        combo: KeyCombo,
    },
    /// Scroll at a point. Positive `dy` scrolls content down, positive `dx` right,
    /// in wheel "lines".
    Scroll {
        at: Point,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<Modifier>,
    },
    FocusWindow {
        window: WindowId,
    },
}

impl Action {
    /// Stable snake-case name of the variant, for logs and metrics.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Click { .. } => "click",
            Self::DoubleClick { .. } => "double_click",
            Self::Move { .. } => "move",
            Self::Type { .. } => "type",
            Self::KeyCombo { .. } => "key_combo",
            Self::Scroll { .. } => "scroll",
            Self::FocusWindow { .. } => "focus_window",
        }
    }

    /// Modifiers held for the duration of this action (empty for most).
    pub fn modifiers(&self) -> &[Modifier] {
        match self {
            Self::Click { modifiers, .. }
            | Self::DoubleClick { modifiers, .. }
            | Self::Move { modifiers, .. }
            | Self::Scroll { modifiers, .. } => modifiers,
            Self::Type { .. } | Self::KeyCombo { .. } | Self::FocusWindow { .. } => &[],
        }
    }

    /// Check structural validity. The daemon must call this before executing.
    ///
    /// # Errors
    /// Returns [`ActionError`] for empty or oversized text, control characters in
    /// typed text, a zero scroll, repeated modifiers, or an overlong move.
    pub fn validate(&self) -> Result<(), ActionError> {
        let mods = self.modifiers();
        for (i, m) in mods.iter().enumerate() {
            if mods[..i].contains(m) {
                return Err(ActionError::DuplicateModifier(*m));
            }
        }
        match self {
            Self::Type { text } => {
                if text.is_empty() {
                    return Err(ActionError::EmptyText);
                }
                let n = text.chars().count();
                if n > MAX_TYPE_CHARS {
                    return Err(ActionError::TextTooLong {
                        chars: n,
                        max: MAX_TYPE_CHARS,
                    });
                }
                // Newlines and tabs are allowed; other control characters could smuggle
                // key presses (e.g. ESC sequences) past the key-combo risk checks.
                if let Some(c) = text
                    .chars()
                    .find(|c| c.is_control() && !matches!(c, '\n' | '\t'))
                {
                    return Err(ActionError::ControlCharacter(c));
                }
                Ok(())
            }
            Self::Scroll { dx: 0, dy: 0, .. } => Err(ActionError::ZeroScroll),
            Self::Move { duration_ms, .. } if *duration_ms > MAX_MOVE_DURATION_MS => {
                Err(ActionError::MoveTooLong {
                    ms: *duration_ms,
                    max: MAX_MOVE_DURATION_MS,
                })
            }
            _ => Ok(()),
        }
    }
}

/// Errors from [`Action::validate`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ActionError {
    #[error("type action has empty text")]
    EmptyText,
    #[error("type action text is {chars} chars; max is {max}")]
    TextTooLong { chars: usize, max: usize },
    #[error("type action text contains control character {0:?}")]
    ControlCharacter(char),
    #[error("scroll action has dx == dy == 0")]
    ZeroScroll,
    #[error("modifier {0} is repeated")]
    DuplicateModifier(Modifier),
    #[error("move duration {ms} ms exceeds {max} ms")]
    MoveTooLong { ms: u32, max: u32 },
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

/// Modifier keys. `Meta` is Cmd on macOS and the Windows/Super key elsewhere.
/// Serializes as its lowercase name; accepts the same aliases as key combos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Modifier {
    Shift,
    Ctrl,
    Alt,
    Meta,
}

impl Modifier {
    pub const ALL: [Self; 4] = [Self::Shift, Self::Ctrl, Self::Alt, Self::Meta];

    const fn name(self) -> &'static str {
        match self {
            Self::Shift => "shift",
            Self::Ctrl => "ctrl",
            Self::Alt => "alt",
            Self::Meta => "meta",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "shift" => Self::Shift,
            "ctrl" | "control" => Self::Ctrl,
            "alt" | "option" | "opt" => Self::Alt,
            "meta" | "cmd" | "command" | "super" | "win" => Self::Meta,
            _ => return None,
        })
    }
}

impl fmt::Display for Modifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl TryFrom<String> for Modifier {
    type Error = KeyParseError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s.trim().to_lowercase()).ok_or(KeyParseError::UnknownKey(s))
    }
}

impl From<Modifier> for String {
    fn from(m: Modifier) -> Self {
        m.name().to_owned()
    }
}

/// Non-character, non-modifier keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NamedKey {
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    /// Function keys F1..=F24.
    F(u8),
}

impl NamedKey {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "enter" | "return" => Self::Enter,
            "escape" | "esc" => Self::Escape,
            "tab" => Self::Tab,
            "backspace" => Self::Backspace,
            "delete" | "del" => Self::Delete,
            "space" => Self::Space,
            "up" => Self::Up,
            "down" => Self::Down,
            "left" => Self::Left,
            "right" => Self::Right,
            "home" => Self::Home,
            "end" => Self::End,
            "pageup" => Self::PageUp,
            "pagedown" => Self::PageDown,
            "insert" => Self::Insert,
            _ => {
                let n: u8 = s.strip_prefix('f')?.parse().ok()?;
                return (1..=24).contains(&n).then_some(Self::F(n));
            }
        })
    }
}

impl fmt::Display for NamedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Enter => "enter",
            Self::Escape => "escape",
            Self::Tab => "tab",
            Self::Backspace => "backspace",
            Self::Delete => "delete",
            Self::Space => "space",
            Self::Up => "up",
            Self::Down => "down",
            Self::Left => "left",
            Self::Right => "right",
            Self::Home => "home",
            Self::End => "end",
            Self::PageUp => "pageup",
            Self::PageDown => "pagedown",
            Self::Insert => "insert",
            Self::F(n) => return write!(f, "f{n}"),
        };
        f.write_str(s)
    }
}

/// A single key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    Modifier(Modifier),
    Named(NamedKey),
    /// A printable character key, stored lowercase for letters.
    Char(char),
    /// A key observed by a monitor that has no portable name (OS-specific code).
    /// Never parsed from text, so it cannot appear in agent-supplied combos.
    Unmapped(u16),
}

impl Key {
    pub const fn is_modifier(self) -> bool {
        matches!(self, Self::Modifier(_))
    }

    pub const fn escape() -> Self {
        Self::Named(NamedKey::Escape)
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Modifier(m) => f.write_str(m.name()),
            Self::Named(n) => n.fmt(f),
            Self::Char('+') => f.write_str("plus"),
            Self::Char(c) => write!(f, "{c}"),
            Self::Unmapped(code) => write!(f, "unmapped:{code}"),
        }
    }
}

impl FromStr for Key {
    type Err = KeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let lower = s.trim().to_lowercase();
        if lower.is_empty() {
            return Err(KeyParseError::Empty);
        }
        if let Some(m) = Modifier::parse(&lower) {
            return Ok(Self::Modifier(m));
        }
        if let Some(n) = NamedKey::parse(&lower) {
            return Ok(Self::Named(n));
        }
        if lower == "plus" {
            return Ok(Self::Char('+'));
        }
        let mut chars = lower.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_control() && !c.is_whitespace() => Ok(Self::Char(c)),
            _ => Err(KeyParseError::UnknownKey(s.trim().to_owned())),
        }
    }
}

/// A chord such as `ctrl+shift+t`: zero or more modifiers followed by one final key.
///
/// The final key may itself be a modifier (e.g. `"shift"` alone). Modifiers are
/// stored sorted and deduplicated, so equal chords compare equal.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KeyCombo {
    modifiers: Vec<Modifier>,
    key: Key,
}

impl KeyCombo {
    /// Build a chord.
    ///
    /// # Errors
    /// Returns [`KeyParseError::DuplicateModifier`] if a modifier repeats, including
    /// when the final key is a modifier already in `modifiers`.
    pub fn new(mut modifiers: Vec<Modifier>, key: Key) -> Result<Self, KeyParseError> {
        modifiers.sort_unstable();
        if let Some(w) = modifiers.windows(2).find(|w| w[0] == w[1]) {
            return Err(KeyParseError::DuplicateModifier(w[0].name().to_owned()));
        }
        if let Key::Modifier(m) = key
            && modifiers.contains(&m)
        {
            return Err(KeyParseError::DuplicateModifier(m.name().to_owned()));
        }
        Ok(Self { modifiers, key })
    }

    pub fn modifiers(&self) -> &[Modifier] {
        &self.modifiers
    }

    pub fn key(&self) -> Key {
        self.key
    }

    /// Keys in press order: modifiers first, then the final key. Release in reverse.
    pub fn press_order(&self) -> impl DoubleEndedIterator<Item = Key> + '_ {
        self.modifiers
            .iter()
            .map(|&m| Key::Modifier(m))
            .chain(std::iter::once(self.key))
    }
}

impl fmt::Display for KeyCombo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for m in &self.modifiers {
            write!(f, "{}+", m.name())?;
        }
        self.key.fmt(f)
    }
}

impl FromStr for KeyCombo {
    type Err = KeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.split('+').collect();
        let (last, init) = parts.split_last().ok_or(KeyParseError::Empty)?;
        let key: Key = last.parse()?;
        let modifiers = init
            .iter()
            .map(|p| match p.parse::<Key>()? {
                Key::Modifier(m) => Ok(m),
                _ => Err(KeyParseError::NonModifierBeforeKey(p.trim().to_owned())),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(modifiers, key)
    }
}

impl TryFrom<String> for KeyCombo {
    type Error = KeyParseError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<KeyCombo> for String {
    fn from(c: KeyCombo) -> Self {
        c.to_string()
    }
}

/// Errors parsing keys and chords.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum KeyParseError {
    #[error("empty key")]
    Empty,
    #[error("unknown key {0:?}")]
    UnknownKey(String),
    #[error("{0:?} is not a modifier but appears before the final key")]
    NonModifierBeforeKey(String),
    #[error("modifier {0:?} repeated")]
    DuplicateModifier(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click(x: i32, y: i32) -> Action {
        Action::Click {
            at: Point::new(x, y),
            button: MouseButton::Left,
            modifiers: vec![],
        }
    }

    #[test]
    fn action_json_round_trip() {
        let actions = [
            click(10, 20),
            Action::Click {
                at: Point::new(1, 1),
                button: MouseButton::Left,
                modifiers: vec![Modifier::Shift, Modifier::Meta],
            },
            Action::DoubleClick {
                at: Point::new(-5, 0),
                button: MouseButton::Right,
                modifiers: vec![],
            },
            Action::Move {
                to: Point::new(1, 2),
                modifiers: vec![],
                duration_ms: 0,
            },
            Action::Move {
                to: Point::new(1, 2),
                modifiers: vec![Modifier::Alt],
                duration_ms: 750,
            },
            Action::Type {
                text: "hello\nworld".into(),
            },
            Action::KeyCombo {
                combo: "ctrl+shift+t".parse().unwrap(),
            },
            Action::Scroll {
                at: Point::new(0, 0),
                dx: 0,
                dy: -3,
                modifiers: vec![Modifier::Ctrl],
            },
            Action::FocusWindow {
                window: WindowId(0xBEEF),
            },
        ];
        for a in actions {
            let json = serde_json::to_string(&a).unwrap();
            let back: Action = serde_json::from_str(&json).unwrap();
            assert_eq!(a, back, "{json}");
        }
    }

    #[test]
    fn action_wire_format() {
        let json = serde_json::to_value(Action::KeyCombo {
            combo: "Cmd+Shift+T".parse().unwrap(),
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({"action": "key_combo", "combo": "shift+meta+t"})
        );

        let a: Action = serde_json::from_str(r#"{"action":"click","at":{"x":1,"y":2}}"#).unwrap();
        assert_eq!(a, click(1, 2));
        // Empty/zero optional fields are omitted on the wire.
        assert_eq!(
            serde_json::to_value(click(1, 2)).unwrap(),
            serde_json::json!({"action": "click", "at": {"x": 1, "y": 2}, "button": "left"})
        );

        let m: Action = serde_json::from_str(
            r#"{"action":"move","to":{"x":3,"y":4},"modifiers":["Cmd","option"],"duration_ms":200}"#,
        )
        .unwrap();
        assert_eq!(m.modifiers(), &[Modifier::Meta, Modifier::Alt]);
        assert_eq!(
            serde_json::to_value(&m).unwrap()["modifiers"],
            serde_json::json!(["meta", "alt"])
        );
        assert!(
            serde_json::from_str::<Action>(
                r#"{"action":"click","at":{"x":1,"y":2},"modifiers":["hyper"]}"#
            )
            .is_err()
        );
    }

    #[test]
    fn action_rejects_unknown_fields_and_variants() {
        assert!(
            serde_json::from_str::<Action>(
                r#"{"action":"click","at":{"x":1,"y":2},"confirmed":true}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<Action>(r#"{"action":"run_shell","cmd":"rm -rf /"}"#).is_err()
        );
        assert!(
            serde_json::from_str::<Action>(r#"{"action":"key_combo","combo":"ctrl+a+b"}"#).is_err()
        );
    }

    #[test]
    fn focus_window_requires_id_not_title() {
        assert!(
            serde_json::from_str::<Action>(r#"{"action":"focus_window","title":"Terminal"}"#)
                .is_err()
        );
    }

    #[test]
    fn validate() {
        assert!(
            Action::Type {
                text: "ok\tfine\n".into()
            }
            .validate()
            .is_ok()
        );
        assert_eq!(
            Action::Type {
                text: String::new()
            }
            .validate(),
            Err(ActionError::EmptyText)
        );
        assert_eq!(
            Action::Type {
                text: "a\u{1b}[2J".into()
            }
            .validate(),
            Err(ActionError::ControlCharacter('\u{1b}'))
        );
        assert!(matches!(
            Action::Type {
                text: "x".repeat(MAX_TYPE_CHARS + 1)
            }
            .validate(),
            Err(ActionError::TextTooLong { .. })
        ));
        assert!(
            Action::Type {
                text: "é".repeat(MAX_TYPE_CHARS)
            }
            .validate()
            .is_ok()
        );
        let scroll = |dx, dy| Action::Scroll {
            at: Point::default(),
            dx,
            dy,
            modifiers: vec![],
        };
        assert_eq!(scroll(0, 0).validate(), Err(ActionError::ZeroScroll));
        assert!(scroll(1, 0).validate().is_ok());

        let mv = |modifiers, duration_ms| Action::Move {
            to: Point::default(),
            modifiers,
            duration_ms,
        };
        assert!(mv(vec![], MAX_MOVE_DURATION_MS).validate().is_ok());
        assert!(matches!(
            mv(vec![], MAX_MOVE_DURATION_MS + 1).validate(),
            Err(ActionError::MoveTooLong { .. })
        ));
        assert_eq!(
            mv(vec![Modifier::Shift, Modifier::Ctrl, Modifier::Shift], 0).validate(),
            Err(ActionError::DuplicateModifier(Modifier::Shift))
        );
        assert_eq!(click(0, 0).modifiers(), &[] as &[Modifier]);
    }

    #[test]
    fn unmapped_keys_display_but_never_parse() {
        assert_eq!(Key::Unmapped(179).to_string(), "unmapped:179");
        assert!("unmapped:179".parse::<Key>().is_err());
    }

    #[test]
    fn key_combo_parsing() {
        let c: KeyCombo = "Meta+ctrl+Enter".parse().unwrap();
        assert_eq!(c.modifiers(), &[Modifier::Ctrl, Modifier::Meta]);
        assert_eq!(c.key(), Key::Named(NamedKey::Enter));
        assert_eq!(c.to_string(), "ctrl+meta+enter");

        let shift: KeyCombo = "shift".parse().unwrap();
        assert_eq!(shift.modifiers(), &[] as &[Modifier]);
        assert_eq!(shift.key(), Key::Modifier(Modifier::Shift));

        assert_eq!(
            "F12".parse::<KeyCombo>().unwrap().key(),
            Key::Named(NamedKey::F(12))
        );
        assert_eq!("ctrl+A".parse::<KeyCombo>().unwrap().key(), Key::Char('a'));
        assert_eq!(
            "ctrl+plus".parse::<KeyCombo>().unwrap().to_string(),
            "ctrl+plus"
        );

        assert!(matches!(
            "f25".parse::<KeyCombo>(),
            Err(KeyParseError::UnknownKey(_))
        ));
        assert!(matches!("".parse::<KeyCombo>(), Err(KeyParseError::Empty)));
        assert!(matches!(
            "ctrl+".parse::<KeyCombo>(),
            Err(KeyParseError::Empty)
        ));
        assert!(matches!(
            "ctrl+ctrl+a".parse::<KeyCombo>(),
            Err(KeyParseError::DuplicateModifier(_))
        ));
        assert!(matches!(
            "shift+shift".parse::<KeyCombo>(),
            Err(KeyParseError::DuplicateModifier(_))
        ));
        assert!(matches!(
            "a+ctrl".parse::<KeyCombo>(),
            Err(KeyParseError::NonModifierBeforeKey(_))
        ));
        assert!(matches!(
            "ctrl+ab".parse::<KeyCombo>(),
            Err(KeyParseError::UnknownKey(_))
        ));
    }

    #[test]
    fn key_combo_display_round_trips() {
        for s in [
            "a",
            "shift+meta+t",
            "alt+f4",
            "ctrl+plus",
            "escape",
            "ctrl+shift+alt+meta+delete",
        ] {
            let c: KeyCombo = s.parse().unwrap();
            assert_eq!(c.to_string().parse::<KeyCombo>().unwrap(), c);
        }
    }

    #[test]
    fn press_order_is_modifiers_then_key() {
        let c: KeyCombo = "shift+ctrl+t".parse().unwrap();
        let keys: Vec<Key> = c.press_order().collect();
        assert_eq!(
            keys,
            vec![
                Key::Modifier(Modifier::Shift),
                Key::Modifier(Modifier::Ctrl),
                Key::Char('t')
            ]
        );
        assert_eq!(c.press_order().next_back(), Some(Key::Char('t')));
    }
}
