use my_remote_proto::{InputEvent, LogicalKey};

const CTRL: i32 = 1;
const ALT: i32 = 2;
const SHIFT: i32 = 4;
const META: i32 = 8;

pub(crate) fn pointer(
    display_id: u32,
    x: i32,
    y: i32,
    action: i32,
    wheel: i32,
) -> Vec<InputEvent> {
    use my_remote_proto::MouseButton::{Left, Right};
    use InputEvent::*;

    let move_ev = if display_id >= 2 {
        MouseMoveOnDisplay { display_id, x, y }
    } else {
        MouseMoveAbs { x, y }
    };
    let mut events = vec![move_ev];
    match action {
        0 => {}
        1 | 2 => {
            let button = if action == 1 { Left } else { Right };
            events.push(MouseButton {
                button,
                pressed: true,
            });
            events.push(MouseButton {
                button,
                pressed: false,
            });
        }
        3 | 4 => events.push(MouseButton {
            button: Left,
            pressed: action == 3,
        }),
        5 => events.push(MouseWheel { dx: 0, dy: wheel }),
        6 => return vec![ReleaseAll],
        _ => return Vec::new(),
    }
    events
}

fn stroke(events: &mut Vec<InputEvent>, key: LogicalKey, modifiers: i32) {
    let modifier_keys = [
        (CTRL, LogicalKey::ControlLeft),
        (ALT, LogicalKey::AltLeft),
        (SHIFT, LogicalKey::ShiftLeft),
        (META, LogicalKey::MetaLeft),
    ];
    let held: Vec<_> = modifier_keys
        .into_iter()
        .filter_map(|(mask, modifier)| (mask & modifiers != 0).then_some(modifier))
        .collect();
    events.extend(
        held.iter()
            .map(|&key| InputEvent::Key { key, pressed: true }),
    );
    events.push(InputEvent::Key { key, pressed: true });
    events.push(InputEvent::Key {
        key,
        pressed: false,
    });
    events.extend(held.into_iter().rev().map(|key| InputEvent::Key {
        key,
        pressed: false,
    }));
}

pub(crate) fn shortcut(key: &str, modifiers: i32) -> Vec<InputEvent> {
    use LogicalKey::*;
    let key = match key {
        "enter" => Enter,
        "backspace" => Backspace,
        "tab" => Tab,
        "escape" => Escape,
        "delete" => Delete,
        "space" => Space,
        "left" => ArrowLeft,
        "right" => ArrowRight,
        "up" => ArrowUp,
        "down" => ArrowDown,
        "home" => Home,
        "end" => End,
        "pageup" => PageUp,
        "pagedown" => PageDown,
        f if f.starts_with('f') || f.starts_with('F') => {
            if let Ok(num) = f[1..].parse::<u8>() {
                if (1..=12).contains(&num) {
                    Function(num)
                } else {
                    return Vec::new();
                }
            } else {
                return Vec::new();
            }
        }
        letter if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphanumeric() => {
            Char(char::from(letter.as_bytes()[0]).to_ascii_lowercase())
        }
        _ => return Vec::new(),
    };
    let mut events = Vec::new();
    stroke(&mut events, key, modifiers);
    events
}

pub(crate) fn text(text: &str) -> Vec<InputEvent> {
    use LogicalKey::*;
    let shifted = "~!@#$%^&*()_+{}|:\"<>?";
    let base = "`1234567890-=[]\\;',./";
    let mut events = Vec::new();
    for ch in text.chars().take(512) {
        let (key, modifiers) = match ch {
            '\n' => (Enter, 0),
            '\t' => (Tab, 0),
            ' ' => (Space, 0),
            ch if ch.is_control() => continue,
            ch if ch.is_ascii_uppercase() => (Char(ch.to_ascii_lowercase()), SHIFT),
            ch => match shifted.find(ch) {
                Some(index) => (Char(char::from(base.as_bytes()[index])), SHIFT),
                None => (Char(ch), 0),
            },
        };
        stroke(&mut events, key, modifiers);
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_modifiers_after_text_and_shortcuts() {
        use InputEvent::Key;
        use LogicalKey::*;
        assert_eq!(
            text("!"),
            vec![
                Key {
                    key: ShiftLeft,
                    pressed: true
                },
                Key {
                    key: Char('1'),
                    pressed: true
                },
                Key {
                    key: Char('1'),
                    pressed: false
                },
                Key {
                    key: ShiftLeft,
                    pressed: false
                },
            ]
        );
        let events = shortcut("tab", ALT | SHIFT);
        assert_eq!(
            events[0],
            Key {
                key: AltLeft,
                pressed: true
            }
        );
        assert_eq!(
            events[5],
            Key {
                key: AltLeft,
                pressed: false
            }
        );
        assert_eq!(
            pointer(2, 100, 200, 0, 0),
            vec![InputEvent::MouseMoveOnDisplay {
                display_id: 2,
                x: 100,
                y: 200
            }]
        );
    }
}
