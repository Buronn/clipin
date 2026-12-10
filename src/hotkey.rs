//! Hotkey representation, parsing ("Ctrl+Alt+F10") and formatting.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

pub const MOD_ALT: u32 = 0x1;
pub const MOD_CONTROL: u32 = 0x2;
pub const MOD_SHIFT: u32 = 0x4;
pub const MOD_WIN: u32 = 0x8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    /// Combination of the MOD_* flags (same values as RegisterHotKey).
    pub modifiers: u32,
    /// Win32 virtual-key code.
    pub vk: u32,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum HotkeyError {
    #[error("the hotkey is empty")]
    Empty,
    #[error("unknown key '{0}'")]
    UnknownKey(String),
    #[error("the hotkey has no main key")]
    MissingKey,
}

/// Named keys besides letters, digits and F1-F24.
const NAMED_KEYS: &[(&str, u32)] = &[
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Left", 0x25),
    ("Up", 0x26),
    ("Right", 0x27),
    ("Down", 0x28),
    ("PrintScreen", 0x2c),
    ("Insert", 0x2d),
    ("Delete", 0x2e),
    ("Pause", 0x13),
    ("ScrollLock", 0x91),
    ("Backspace", 0x08),
    ("Tab", 0x09),
    ("Enter", 0x0d),
    ("Escape", 0x1b),
    ("NumMultiply", 0x6a),
    ("NumAdd", 0x6b),
    ("NumSubtract", 0x6d),
    ("NumDecimal", 0x6e),
    ("NumDivide", 0x6f),
];

pub fn key_name(vk: u32) -> String {
    match vk {
        0x30..=0x39 | 0x41..=0x5a => char::from_u32(vk).map(String::from).unwrap_or_default(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x70..=0x87 => format!("F{}", vk - 0x6f),
        _ => NAMED_KEYS
            .iter()
            .find(|(_, code)| *code == vk)
            .map(|(name, _)| (*name).to_string())
            .unwrap_or_else(|| format!("VK{vk:02X}")),
    }
}

fn parse_key(token: &str) -> Option<u32> {
    let upper = token.to_ascii_uppercase();
    if upper.len() == 1 {
        let c = upper.as_bytes()[0];
        if c.is_ascii_uppercase() || c.is_ascii_digit() {
            return Some(u32::from(c));
        }
    }
    if let Some(n) = upper.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(0x6f + n);
        }
    }
    if let Some(n) = upper
        .strip_prefix("NUM")
        .and_then(|n| n.parse::<u32>().ok())
    {
        if n <= 9 {
            return Some(0x60 + n);
        }
    }
    if let Some(hex) = upper.strip_prefix("VK") {
        if let Ok(code) = u32::from_str_radix(hex, 16) {
            return Some(code);
        }
    }
    NAMED_KEYS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(token))
        .map(|(_, code)| *code)
}

impl FromStr for Hotkey {
    type Err = HotkeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.is_empty() {
            return Err(HotkeyError::Empty);
        }
        let mut modifiers = 0;
        let mut vk = None;
        for token in s.split('+').map(str::trim).filter(|t| !t.is_empty()) {
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers |= MOD_CONTROL,
                "alt" => modifiers |= MOD_ALT,
                "shift" => modifiers |= MOD_SHIFT,
                "win" | "windows" => modifiers |= MOD_WIN,
                _ => {
                    vk = Some(
                        parse_key(token).ok_or_else(|| HotkeyError::UnknownKey(token.into()))?,
                    )
                }
            }
        }
        Ok(Hotkey {
            modifiers,
            vk: vk.ok_or(HotkeyError::MissingKey)?,
        })
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if self.modifiers & MOD_CONTROL != 0 {
            parts.push("Ctrl".to_string());
        }
        if self.modifiers & MOD_ALT != 0 {
            parts.push("Alt".to_string());
        }
        if self.modifiers & MOD_SHIFT != 0 {
            parts.push("Shift".to_string());
        }
        if self.modifiers & MOD_WIN != 0 {
            parts.push("Win".to_string());
        }
        parts.push(key_name(self.vk));
        f.write_str(&parts.join("+"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        for text in [
            "Alt+F10",
            "Ctrl+Shift+S",
            "Ctrl+Alt+Num5",
            "PrintScreen",
            "Win+Home",
        ] {
            let key: Hotkey = text.parse().expect(text);
            assert_eq!(key.to_string(), text);
        }
    }

    #[test]
    fn parses_case_insensitively() {
        let key: Hotkey = "ctrl + alt + f9".parse().unwrap();
        assert_eq!(
            key,
            Hotkey {
                modifiers: MOD_CONTROL | MOD_ALT,
                vk: 0x78
            }
        );
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!("".parse::<Hotkey>(), Err(HotkeyError::Empty));
        assert_eq!("Ctrl+Alt".parse::<Hotkey>(), Err(HotkeyError::MissingKey));
        assert!(matches!(
            "Ctrl+Foo".parse::<Hotkey>(),
            Err(HotkeyError::UnknownKey(_))
        ));
    }
}
