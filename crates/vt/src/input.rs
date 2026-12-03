use paneo_protocol::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use crate::TerminalModes;

/// Encode a `KeyEvent` into raw terminal input bytes for the active pane's PTY.
pub fn encode_key_to_pty(key: &KeyEvent, modes: TerminalModes) -> Vec<u8> {
    let m = key.modifiers;
    let xterm_mod = xterm_modifier_param(m);

    match key.code {
        KeyCode::Char(c) => {
            let mut out = Vec::new();
            if m.alt {
                out.push(0x1b);
            }
            if m.ctrl {
                if let Some(ctrl_byte) = ctrl_char_byte(c) {
                    out.push(ctrl_byte);
                } else {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            } else {
                let ch = if m.shift && c.is_ascii_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c
                };
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            out
        }
        KeyCode::Enter => {
            if m.alt {
                vec![0x1b, b'\r']
            } else {
                vec![b'\r']
            }
        }
        KeyCode::Tab => {
            if m.shift {
                b"\x1b[Z".to_vec()
            } else if m.alt {
                vec![0x1b, b'\t']
            } else {
                vec![b'\t']
            }
        }
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace => {
            if m.alt {
                vec![0x1b, 0x7f]
            } else if m.ctrl {
                vec![0x08]
            } else {
                vec![0x7f]
            }
        }
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => encode_cursor_key('A', modes.app_cursor, xterm_mod),
        KeyCode::Down => encode_cursor_key('B', modes.app_cursor, xterm_mod),
        KeyCode::Right => encode_cursor_key('C', modes.app_cursor, xterm_mod),
        KeyCode::Left => encode_cursor_key('D', modes.app_cursor, xterm_mod),
        KeyCode::Home => encode_cursor_key('H', modes.app_cursor, xterm_mod),
        KeyCode::End => encode_cursor_key('F', modes.app_cursor, xterm_mod),
        KeyCode::Insert => encode_tilde_key(2, xterm_mod),
        KeyCode::Delete => encode_tilde_key(3, xterm_mod),
        KeyCode::PageUp => encode_tilde_key(5, xterm_mod),
        KeyCode::PageDown => encode_tilde_key(6, xterm_mod),
        KeyCode::F(n) => encode_function_key(n, xterm_mod),
    }
}

pub fn encode_paste_to_pty(text: &str, modes: TerminalModes) -> Vec<u8> {
    if modes.bracketed_paste {
        let mut out = Vec::with_capacity(text.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(text.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        text.as_bytes().to_vec()
    }
}

/// Encode pane-local (0-based) mouse events when the inner app has enabled mouse reporting.
pub fn encode_mouse_to_pty(
    ev: MouseEvent,
    local_col: u16,
    local_row: u16,
    modes: TerminalModes,
) -> Option<Vec<u8>> {
    if !modes.mouse_mode {
        return None;
    }

    let mut cb: u8 = match ev.kind {
        MouseEventKind::Down(MouseButton::Left) => 0,
        MouseEventKind::Down(MouseButton::Middle) => 1,
        MouseEventKind::Down(MouseButton::Right) => 2,
        MouseEventKind::Up(btn) => {
            if modes.mouse_sgr {
                match btn {
                    MouseButton::Left => 0,
                    MouseButton::Middle => 1,
                    MouseButton::Right => 2,
                }
            } else {
                3
            }
        }
        MouseEventKind::Drag(btn) => {
            if !modes.mouse_drag && !modes.mouse_motion {
                return None;
            }
            32 + match btn {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
            }
        }
        MouseEventKind::Moved => {
            if !modes.mouse_motion {
                return None;
            }
            35
        }
        MouseEventKind::ScrollUp => 64,
        MouseEventKind::ScrollDown => 65,
    };

    if ev.modifiers.shift {
        cb |= 4;
    }
    if ev.modifiers.alt {
        cb |= 8;
    }
    if ev.modifiers.ctrl {
        cb |= 16;
    }

    let x = local_col.saturating_add(1);
    let y = local_row.saturating_add(1);

    if modes.mouse_sgr {
        let suffix = if matches!(ev.kind, MouseEventKind::Up(_)) {
            'm'
        } else {
            'M'
        };
        Some(format!("\x1b[<{cb};{x};{y}{suffix}").into_bytes())
    } else if x <= 223 && y <= 223 {
        Some(vec![0x1b, b'[', b'M', cb + 32, (x as u8) + 32, (y as u8) + 32])
    } else {
        None
    }
}

fn xterm_modifier_param(m: KeyModifiers) -> Option<u8> {
    let mut bits = 0u8;
    if m.shift {
        bits |= 1;
    }
    if m.alt {
        bits |= 2;
    }
    if m.ctrl {
        bits |= 4;
    }
    if bits == 0 { None } else { Some(bits + 1) }
}

fn encode_cursor_key(final_char: char, app_cursor: bool, xterm_mod: Option<u8>) -> Vec<u8> {
    if let Some(param) = xterm_mod {
        format!("\x1b[1;{param}{final_char}").into_bytes()
    } else if app_cursor {
        format!("\x1bO{final_char}").into_bytes()
    } else {
        format!("\x1b[{final_char}").into_bytes()
    }
}

fn encode_tilde_key(num: u8, xterm_mod: Option<u8>) -> Vec<u8> {
    if let Some(param) = xterm_mod {
        format!("\x1b[{num};{param}~").into_bytes()
    } else {
        format!("\x1b[{num}~").into_bytes()
    }
}

fn encode_function_key(n: u8, xterm_mod: Option<u8>) -> Vec<u8> {
    match n {
        1..=4 => {
            let ch = match n {
                1 => 'P',
                2 => 'Q',
                3 => 'R',
                4 => 'S',
                _ => unreachable!(),
            };
            if let Some(param) = xterm_mod {
                format!("\x1b[1;{param}{ch}").into_bytes()
            } else {
                format!("\x1bO{ch}").into_bytes()
            }
        }
        5 => encode_tilde_key(15, xterm_mod),
        6 => encode_tilde_key(17, xterm_mod),
        7 => encode_tilde_key(18, xterm_mod),
        8 => encode_tilde_key(19, xterm_mod),
        9 => encode_tilde_key(20, xterm_mod),
        10 => encode_tilde_key(21, xterm_mod),
        11 => encode_tilde_key(23, xterm_mod),
        12 => encode_tilde_key(24, xterm_mod),
        _ => Vec::new(),
    }
}

fn ctrl_char_byte(c: char) -> Option<u8> {
    match c {
        ' ' | '@' => Some(0x00),
        'a'..='z' => Some((c as u8) - b'a' + 1),
        'A'..='Z' => Some((c as u8) - b'A' + 1),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' | '/' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}
