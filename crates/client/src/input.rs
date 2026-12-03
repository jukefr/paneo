use crossterm::event::{
    Event, KeyCode as CtKeyCode, KeyEvent as CtKeyEvent, KeyEventKind, KeyModifiers as CtMods,
    MouseButton as CtMouseButton, MouseEvent as CtMouseEvent, MouseEventKind as CtMouseKind,
};
use paneo_protocol::{
    ClientMessage, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind, Size,
};

pub fn translate_event(ev: Event) -> Option<ClientMessage> {
    match ev {
        Event::Key(ke) => translate_key(ke).map(ClientMessage::Key),
        Event::Mouse(me) => translate_mouse(me).map(ClientMessage::Mouse),
        Event::Resize(cols, rows) => Some(ClientMessage::Resize(Size { cols, rows })),
        Event::Paste(text) => Some(ClientMessage::Paste(text)),
        Event::FocusGained => Some(ClientMessage::FocusChanged(true)),
        Event::FocusLost => Some(ClientMessage::FocusChanged(false)),
    }
}

fn translate_mods(m: CtMods) -> KeyModifiers {
    KeyModifiers {
        ctrl: m.contains(CtMods::CONTROL),
        alt: m.contains(CtMods::ALT),
        shift: m.contains(CtMods::SHIFT),
        super_key: m.contains(CtMods::SUPER),
    }
}

fn translate_key(ke: CtKeyEvent) -> Option<KeyEvent> {
    if matches!(ke.kind, KeyEventKind::Release) {
        return None;
    }

    let mut modifiers = translate_mods(ke.modifiers);
    let code = match ke.code {
        CtKeyCode::Char('\0') => {
            // Legacy terminals report Ctrl+Space as NUL (`\0`).
            modifiers.ctrl = true;
            KeyCode::Char(' ')
        }
        CtKeyCode::Char(c) => KeyCode::Char(c),
        CtKeyCode::Enter => KeyCode::Enter,
        CtKeyCode::Tab => KeyCode::Tab,
        CtKeyCode::BackTab => {
            modifiers.shift = true;
            KeyCode::BackTab
        }
        CtKeyCode::Backspace => KeyCode::Backspace,
        CtKeyCode::Esc => KeyCode::Esc,
        CtKeyCode::Left => KeyCode::Left,
        CtKeyCode::Right => KeyCode::Right,
        CtKeyCode::Up => KeyCode::Up,
        CtKeyCode::Down => KeyCode::Down,
        CtKeyCode::Home => KeyCode::Home,
        CtKeyCode::End => KeyCode::End,
        CtKeyCode::PageUp => KeyCode::PageUp,
        CtKeyCode::PageDown => KeyCode::PageDown,
        CtKeyCode::Insert => KeyCode::Insert,
        CtKeyCode::Delete => KeyCode::Delete,
        CtKeyCode::F(n) => KeyCode::F(n),
        _ => return None,
    };

    Some(KeyEvent { code, modifiers })
}

fn translate_mouse(me: CtMouseEvent) -> Option<MouseEvent> {
    let kind = match me.kind {
        CtMouseKind::Down(b) => MouseEventKind::Down(translate_button(b)),
        CtMouseKind::Up(b) => MouseEventKind::Up(translate_button(b)),
        CtMouseKind::Drag(b) => MouseEventKind::Drag(translate_button(b)),
        CtMouseKind::Moved => MouseEventKind::Moved,
        CtMouseKind::ScrollUp => MouseEventKind::ScrollUp,
        CtMouseKind::ScrollDown => MouseEventKind::ScrollDown,
        _ => return None,
    };
    Some(MouseEvent {
        kind,
        col: me.column,
        row: me.row,
        modifiers: translate_mods(me.modifiers),
    })
}

fn translate_button(b: CtMouseButton) -> MouseButton {
    match b {
        CtMouseButton::Left => MouseButton::Left,
        CtMouseButton::Right => MouseButton::Right,
        CtMouseButton::Middle => MouseButton::Middle,
    }
}
