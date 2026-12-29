//! One table from Astra's key names to XKB keysym names, for both ways Wayland takes a key: the
//! portal's `preferred_trigger` and Hyprland's config.
//!
//! There were two copies until 0.2.1. Punctuation was only ever added to Hyprland's, so KDE was
//! asked for "SHIFT+`", knew no such key and offered "None" for Astra's default keys.

/// The XKB keysym name of an Astra key token. Letters come back lower-case. A token nobody listed
/// passes through as written: the compositor may still know it, and if not, the person chooses.
pub(crate) fn keysym_name(key: &str) -> String {
    let key = key.to_ascii_lowercase();
    // F1…F24 keep their upper-case form.
    if key.strip_prefix('f').is_some_and(|n| n.len() <= 2 && n.parse::<u8>().is_ok()) {
        return key.to_ascii_uppercase();
    }
    // The number pad: "num7" is another key than "7".
    if let Some(digit) = key.strip_prefix("num").filter(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit()) {
        return format!("KP_{digit}");
    }
    let name = match key.as_str() {
        "enter" | "return" => "Return",
        "tab" => "Tab",
        "escape" | "esc" => "Escape",
        "backspace" => "BackSpace",
        "delete" | "del" => "Delete",
        "insert" | "ins" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" | "pgup" => "Prior",
        "pagedown" | "pgdn" => "Next",
        "up" => "Up",
        "down" => "Down",
        "left" => "Left",
        "right" => "Right",
        "capslock" => "Caps_Lock",
        "numlock" => "Num_Lock",
        "scrolllock" => "Scroll_Lock",
        "printscreen" => "Print",
        "pause" => "Pause",
        "menu" => "Menu",
        "nummul" => "KP_Multiply",
        "numadd" => "KP_Add",
        "numsub" => "KP_Subtract",
        "numdec" => "KP_Decimal",
        "numdiv" => "KP_Divide",
        "`" => "grave",
        "-" => "minus",
        "=" => "equal",
        "[" => "bracketleft",
        "]" => "bracketright",
        "\\" => "backslash",
        ";" => "semicolon",
        "'" => "apostrophe",
        "," => "comma",
        "." => "period",
        "/" => "slash",
        other => other,
    };
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::keysym_name;

    /// Every sign Astra's settings can record has a name XKB knows: handed on as itself, no
    /// compositor understands it.
    ///
    /// **Mutation:** take the "`" line out: red, and it is the default push-to-talk key.
    #[test]
    fn no_sign_is_handed_on_as_itself() {
        for sign in ["`", "-", "=", "[", "]", "\\", ";", "'", ",", ".", "/"] {
            let name = keysym_name(sign);
            assert!(name.len() > 1 && name.chars().all(|c| c.is_ascii_lowercase()), "{sign}: {name}");
        }
        assert_eq!(keysym_name("`"), "grave");
    }

    #[test]
    fn letters_digits_and_named_keys() {
        for (key, name) in [
            ("A", "a"),
            ("7", "7"),
            ("f1", "F1"),
            ("F12", "F12"),
            ("f", "f"),
            ("Space", "space"),
            ("PageUp", "Prior"),
            ("PrintScreen", "Print"),
            ("CapsLock", "Caps_Lock"),
            ("num7", "KP_7"),
            ("numadd", "KP_Add"),
        ] {
            assert_eq!(keysym_name(key), name, "{key}");
        }
    }
}
