//! Which keys produce a character on the user's keyboard layout.

use serde_json::Value;
use std::{collections::HashMap, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};
use unicode_normalization::UnicodeNormalization;
use xkbcommon::xkb;

const KEY_ENTER: u16 = 28;
const KEY_TAB: u16 = 15;
const KEY_SHIFT: u16 = 42;
const KEY_LEVEL3: u16 = 100;
/// Combining characters and the dead keysyms that type them.
const DEAD_KEYS: [(char, u32); 13] = [
    ('\u{300}', 0xfe50),
    ('\u{301}', 0xfe51),
    ('\u{302}', 0xfe52),
    ('\u{303}', 0xfe53),
    ('\u{304}', 0xfe54),
    ('\u{306}', 0xfe55),
    ('\u{307}', 0xfe56),
    ('\u{308}', 0xfe57),
    ('\u{30a}', 0xfe58),
    ('\u{30b}', 0xfe59),
    ('\u{30c}', 0xfe5a),
    ('\u{327}', 0xfe5b),
    ('\u{328}', 0xfe5c),
];

pub type Stroke = (u16, Vec<u16>);

#[derive(Default)]
struct Names {
    model: String,
    layout: String,
    variant: String,
    options: String,
}

/// The Hyprland layout; elsewhere the XKB defaults apply.
async fn configured() -> Names {
    let output = timeout(
        Duration::from_secs(2),
        Command::new("hyprctl")
            .args(["devices", "-j"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let Ok(Ok(output)) = output else {
        return Names::default();
    };
    let devices: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let keyboards = devices["keyboards"].as_array();
    let Some(keyboard) = keyboards.and_then(|keyboards| {
        keyboards
            .iter()
            .find(|keyboard| keyboard["main"] == true)
            .or_else(|| keyboards.first())
    }) else {
        return Names::default();
    };
    let text = |key: &str| keyboard[key].as_str().unwrap_or_default().replace('\0', "");
    Names {
        model: text("model"),
        layout: text("layout"),
        variant: text("variant"),
        options: text("options"),
    }
}

#[derive(Default)]
pub struct Layout(HashMap<u32, Stroke>);

impl Layout {
    pub async fn current() -> Self {
        Self::compile(&configured().await)
    }

    fn compile(names: &Names) -> Self {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let Some(keymap) = xkb::Keymap::new_from_names(
            &context,
            "",
            &names.model,
            &names.layout,
            &names.variant,
            Some(names.options.clone()).filter(|options| !options.is_empty()),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        ) else {
            eprintln!("Could not read the keyboard layout; typed text goes through the clipboard");
            return Self::default();
        };
        let mask = |name: &str| {
            let index = keymap.mod_get_index(name);
            if index == xkb::MOD_INVALID {
                0
            } else {
                1 << index
            }
        };
        let shift = mask(xkb::MOD_NAME_SHIFT);
        let level3 = mask(xkb::MOD_NAME_ISO_LEVEL3_SHIFT);
        let mut state = xkb::State::new(&keymap);
        let mut table = HashMap::new();
        let first = keymap.min_keycode().raw().max(9);
        let last = keymap.max_keycode().raw();
        // Keys of the main block win over remote-control codes, then fewer modifiers win.
        for codes in [first..=last.min(255), 256..=last] {
            for (held, modifiers) in [
                (0, vec![]),
                (shift, vec![KEY_SHIFT]),
                (level3, vec![KEY_LEVEL3]),
                (shift | level3, vec![KEY_SHIFT, KEY_LEVEL3]),
            ] {
                state.update_mask(held, 0, 0, 0, 0, 0);
                for code in codes.clone() {
                    let symbol = state.key_get_one_sym(xkb::Keycode::new(code)).raw();
                    if symbol != 0
                        && let Ok(key) = u16::try_from(code - 8)
                        && key < super::device::KEY_LIMIT
                    {
                        table
                            .entry(symbol)
                            .or_insert_with(|| (key, modifiers.clone()));
                    }
                }
            }
        }
        Self(table)
    }

    /// Key presses that type the character, using a dead key when needed.
    pub fn strokes(&self, ch: char) -> Option<Vec<Stroke>> {
        match ch {
            '\n' => return Some(vec![(KEY_ENTER, Vec::new())]),
            '\t' => return Some(vec![(KEY_TAB, Vec::new())]),
            _ => (),
        }
        let symbol = xkb::utf32_to_keysym(ch.into()).raw();
        if let Some(stroke) = self.0.get(&symbol) {
            return Some(vec![stroke.clone()]);
        }
        let parts: Vec<char> = std::iter::once(ch).nfd().collect();
        let [base, mark] = parts[..] else {
            return None;
        };
        let dead = DEAD_KEYS.iter().find(|(combining, _)| *combining == mark)?;
        let mut strokes = vec![self.0.get(&dead.1)?.clone()];
        strokes.extend(self.strokes(base)?);
        Some(strokes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(name: &str, variant: &str) -> Layout {
        Layout::compile(&Names {
            layout: name.to_owned(),
            variant: variant.to_owned(),
            ..Names::default()
        })
    }

    #[test]
    fn finds_keys_and_modifiers_on_the_layout() {
        let us = layout("us", "");
        assert_eq!(us.strokes('a'), Some(vec![(30, vec![])]));
        assert_eq!(us.strokes('A'), Some(vec![(30, vec![KEY_SHIFT])]));
        assert_eq!(us.strokes('!'), Some(vec![(2, vec![KEY_SHIFT])]));
        assert_eq!(us.strokes('😀'), None);
        let french = layout("fr", "");
        assert_eq!(french.strokes('a'), Some(vec![(16, vec![])]));
    }

    #[test]
    fn combines_dead_keys() {
        let international = layout("us", "intl");
        let strokes = international.strokes('ê').expect("dead circumflex");
        assert!(!strokes.is_empty());
    }
}
