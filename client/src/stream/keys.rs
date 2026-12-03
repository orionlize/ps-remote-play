// SPDX-License-Identifier: AGPL-3.0-only
//! The keyboard as a stand-in gamepad, for when none is plugged in. Enough to
//! get around the console's menus; games want a real gamepad.

use chiaki::controller::Button;

use super::Pad;

enum Key {
    Press(Button),
    LeftStick(i16, i16),
    RightStick(i16, i16),
    L2,
    R2,
}

const FULL: i16 = i16::MAX;

/// By GPUI's key names (lowercase letters, "up", "enter", ...).
fn key(name: &str) -> Option<Key> {
    use Key::*;
    Some(match name {
        "up" => Press(Button::DpadUp),
        "down" => Press(Button::DpadDown),
        "left" => Press(Button::DpadLeft),
        "right" => Press(Button::DpadRight),
        "enter" => Press(Button::Cross),
        "backspace" => Press(Button::Circle),
        "q" => Press(Button::Square),
        "e" => Press(Button::Triangle),
        "z" => Press(Button::L1),
        "c" => Press(Button::R1),
        "1" => L2,
        "3" => R2,
        "o" => Press(Button::Options),
        "p" => Press(Button::Ps),
        "t" => Press(Button::Touchpad),
        "w" => LeftStick(0, -FULL),
        "s" => LeftStick(0, FULL),
        "a" => LeftStick(-FULL, 0),
        "d" => LeftStick(FULL, 0),
        "i" => RightStick(0, -FULL),
        "k" => RightStick(0, FULL),
        "j" => RightStick(-FULL, 0),
        "l" => RightStick(FULL, 0),
        _ => return None,
    })
}

/// For the stream menu.
pub const LEGEND: &[(&str, &str)] = &[
    ("方向键", "十字键"),
    ("Enter", "×"),
    ("Backspace", "○"),
    ("Q / E", "□ / △"),
    ("W A S D", "左摇杆"),
    ("I J K L", "右摇杆"),
    ("Z / C", "L1 / R1"),
    ("1 / 3", "L2 / R2"),
    ("O", "OPTIONS"),
    ("P", "PS 键"),
    ("T", "触摸板"),
];

pub fn is_mapped(name: &str) -> bool {
    key(name).is_some()
}

/// The pad that the held keys make.
pub fn pad<'a>(held: impl IntoIterator<Item = &'a str>) -> Pad {
    let mut pad = Pad::default();
    let (mut left, mut right) = ((0i32, 0i32), (0i32, 0i32));
    for name in held {
        match key(name) {
            Some(Key::Press(b)) => {
                let bit = Button::ALL.iter().position(|&x| x == b).unwrap();
                pad.buttons |= 1 << bit;
            }
            Some(Key::LeftStick(x, y)) => left = (left.0 + i32::from(x), left.1 + i32::from(y)),
            Some(Key::RightStick(x, y)) => right = (right.0 + i32::from(x), right.1 + i32::from(y)),
            Some(Key::L2) => pad.l2 = u8::MAX,
            Some(Key::R2) => pad.r2 = u8::MAX,
            None => {}
        }
    }
    let clamp = |v: i32| v.clamp(-i32::from(FULL), i32::from(FULL)) as i16;
    pad.left = (clamp(left.0), clamp(left.1));
    pad.right = (clamp(right.0), clamp(right.1));
    pad
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_keys_make_one_pad() {
        let p = pad(["enter", "w", "d", "1"]);
        let cross = Button::ALL
            .iter()
            .position(|&b| b == Button::Cross)
            .unwrap();
        assert_eq!(p.buttons, 1 << cross);
        assert_eq!(p.left, (FULL, -FULL));
        assert_eq!(p.l2, 255);
        // Opposite directions cancel out.
        assert_eq!(pad(["a", "d"]).left, (0, 0));
        assert_eq!(pad(["f12"]), Pad::default());
    }
}
