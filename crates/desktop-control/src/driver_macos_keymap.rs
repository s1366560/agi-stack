//! Pure cross-platform macOS Carbon virtual keycode and `CGEventFlags` mapping.

/// Maps a logical key token to a macOS Carbon virtual keycode (`Events.h`).
pub fn macos_keycode_for_token(token: &str) -> Result<u16, String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err("key token must not be empty".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    // Standard US ANSI layout virtual keycodes from Carbon <HIToolbox/Events.h>.
    const ANSI_MAP: &str = "asdfhgzxcv\0bqweryt123465=97-80]ou[ip\0lj'k;\\,/nm.";
    if lower.len() == 1 && lower != "\0" {
        if let Some(code) = ANSI_MAP.find(&lower) {
            return Ok(code as u16);
        }
    }
    let code = match lower.as_str() {
        "cmd" | "command" | "meta" | "super" | "win" | "super_l" => 0x37,
        "rcommand" | "rcmd" | "super_r" => 0x36,
        "shift" | "shift_l" => 0x38,
        "rshift" | "shift_r" => 0x3C,
        "capslock" | "caps_lock" => 0x39,
        "option" | "alt" | "alt_l" => 0x3A,
        "roption" | "ralt" | "alt_r" => 0x3D,
        "ctrl" | "control" | "control_l" => 0x3B,
        "rctrl" | "rcontrol" | "control_r" => 0x3E,
        "fn" | "function" => 0x3F,
        "return" | "enter" => 0x24,
        "tab" => 0x30,
        "space" => 0x31,
        "`" | "grave" | "backtick" => 0x32,
        "backspace" => 0x33,
        "esc" | "escape" => 0x35,
        "delete" | "del" | "forwarddelete" => 0x75,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" | "page_up" => 0x74,
        "pagedown" | "page_down" => 0x79,
        "left" | "arrowleft" => 0x7B,
        "right" | "arrowright" => 0x7C,
        "down" | "arrowdown" => 0x7D,
        "up" | "arrowup" => 0x7E,
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        _ => return Err(format!("unsupported macOS key token '{token}'")),
    };
    Ok(code)
}

/// Returns the `CGEventFlags` bitmask for a macOS virtual modifier keycode.
pub const fn macos_modifier_flag_for_keycode(keycode: u16) -> u64 {
    match keycode {
        0x39 => 0x0001_0000,        // kCGEventFlagMaskAlphaShift
        0x38 | 0x3C => 0x0002_0000, // kCGEventFlagMaskShift
        0x3B | 0x3E => 0x0004_0000, // kCGEventFlagMaskControl
        0x3A | 0x3D => 0x0008_0000, // kCGEventFlagMaskAlternate
        0x37 | 0x36 => 0x0010_0000, // kCGEventFlagMaskCommand
        0x3F => 0x0080_0000,        // kCGEventFlagMaskSecondaryFn
        _ => 0,
    }
}

/// Resolves modifier key tokens into `(keycodes, combined_cg_event_flags)`.
pub fn macos_modifier_flags_from_tokens(modifiers: &[String]) -> Result<(Vec<u16>, u64), String> {
    let mut codes = Vec::with_capacity(modifiers.len());
    let mut flags = 0u64;
    for token in modifiers {
        let code = macos_keycode_for_token(token)?;
        let flag = macos_modifier_flag_for_keycode(code);
        if flag == 0 {
            return Err(format!("token '{token}' is not a macOS modifier key"));
        }
        if !codes.contains(&code) {
            codes.push(code);
        }
        flags |= flag;
    }
    Ok((codes, flags))
}
