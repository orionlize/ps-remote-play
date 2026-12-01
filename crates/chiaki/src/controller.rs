// SPDX-License-Identifier: AGPL-3.0-only
//! Controller input (`ChiakiControllerState`).

use std::fmt;

use crate::sys;

/// Digital buttons. L2 / R2 are analog; see [`ControllerState::set_triggers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Button {
    Cross,
    Circle,
    Square,
    Triangle,
    DpadLeft,
    DpadRight,
    DpadUp,
    DpadDown,
    L1,
    R1,
    L3,
    R3,
    Options,
    Create,
    Touchpad,
    Ps,
}

impl Button {
    pub const ALL: [Button; 16] = [
        Button::Cross,
        Button::Circle,
        Button::Square,
        Button::Triangle,
        Button::DpadLeft,
        Button::DpadRight,
        Button::DpadUp,
        Button::DpadDown,
        Button::L1,
        Button::R1,
        Button::L3,
        Button::R3,
        Button::Options,
        Button::Create,
        Button::Touchpad,
        Button::Ps,
    ];

    fn bit(self) -> u32 {
        match self {
            Button::Cross => sys::CHIAKI_CONTROLLER_BUTTON_CROSS,
            Button::Circle => sys::CHIAKI_CONTROLLER_BUTTON_MOON,
            Button::Square => sys::CHIAKI_CONTROLLER_BUTTON_BOX,
            Button::Triangle => sys::CHIAKI_CONTROLLER_BUTTON_PYRAMID,
            Button::DpadLeft => sys::CHIAKI_CONTROLLER_BUTTON_DPAD_LEFT,
            Button::DpadRight => sys::CHIAKI_CONTROLLER_BUTTON_DPAD_RIGHT,
            Button::DpadUp => sys::CHIAKI_CONTROLLER_BUTTON_DPAD_UP,
            Button::DpadDown => sys::CHIAKI_CONTROLLER_BUTTON_DPAD_DOWN,
            Button::L1 => sys::CHIAKI_CONTROLLER_BUTTON_L1,
            Button::R1 => sys::CHIAKI_CONTROLLER_BUTTON_R1,
            Button::L3 => sys::CHIAKI_CONTROLLER_BUTTON_L3,
            Button::R3 => sys::CHIAKI_CONTROLLER_BUTTON_R3,
            Button::Options => sys::CHIAKI_CONTROLLER_BUTTON_OPTIONS,
            Button::Create => sys::CHIAKI_CONTROLLER_BUTTON_SHARE,
            Button::Touchpad => sys::CHIAKI_CONTROLLER_BUTTON_TOUCHPAD,
            Button::Ps => sys::CHIAKI_CONTROLLER_BUTTON_PS,
        }
    }

    /// Short lowercase name, as accepted by [`Button::from_name`].
    pub fn name(self) -> &'static str {
        match self {
            Button::Cross => "cross",
            Button::Circle => "circle",
            Button::Square => "square",
            Button::Triangle => "triangle",
            Button::DpadLeft => "left",
            Button::DpadRight => "right",
            Button::DpadUp => "up",
            Button::DpadDown => "down",
            Button::L1 => "l1",
            Button::R1 => "r1",
            Button::L3 => "l3",
            Button::R3 => "r3",
            Button::Options => "options",
            Button::Create => "create",
            Button::Touchpad => "touchpad",
            Button::Ps => "ps",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Button::ALL.into_iter().find(|b| b.name() == name)
    }
}

/// Full controller state. The session sends it to the console whenever it
/// changes.
#[derive(Clone, Copy)]
pub struct ControllerState(pub(crate) sys::ChiakiControllerState);

impl ControllerState {
    /// Nothing pressed, sticks centered, controller at rest.
    pub fn idle() -> Self {
        let mut raw = sys::ChiakiControllerState::default();
        // SAFETY: raw is a valid, writable state.
        unsafe { sys::chiaki_controller_state_set_idle(&mut raw) };
        ControllerState(raw)
    }

    pub fn set_button(&mut self, button: Button, pressed: bool) {
        if pressed {
            self.0.buttons |= button.bit();
        } else {
            self.0.buttons &= !button.bit();
        }
    }

    pub fn is_pressed(&self, button: Button) -> bool {
        self.0.buttons & button.bit() != 0
    }

    /// Analog L2 / R2, 0 (released) to 255 (fully pressed).
    pub fn set_triggers(&mut self, l2: u8, r2: u8) {
        self.0.l2_state = l2;
        self.0.r2_state = r2;
    }

    /// Stick positions as (x, y), 0 = centered.
    pub fn set_sticks(&mut self, left: (i16, i16), right: (i16, i16)) {
        (self.0.left_x, self.0.left_y) = left;
        (self.0.right_x, self.0.right_y) = right;
    }
}

impl Default for ControllerState {
    fn default() -> Self {
        Self::idle()
    }
}

impl fmt::Debug for ControllerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pressed: Vec<_> = Button::ALL
            .into_iter()
            .filter(|&b| self.is_pressed(b))
            .map(Button::name)
            .collect();
        f.debug_struct("ControllerState")
            .field("pressed", &pressed)
            .field("l2", &self.0.l2_state)
            .field("r2", &self.0.r2_state)
            .field("left", &(self.0.left_x, self.0.left_y))
            .field("right", &(self.0.right_x, self.0.right_y))
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_names_round_trip() {
        for b in Button::ALL {
            assert_eq!(Button::from_name(b.name()), Some(b));
        }
        assert_eq!(Button::from_name("x"), None);
    }

    #[test]
    fn press_and_release() {
        let mut state = ControllerState::idle();
        assert_eq!(state.0.buttons, 0);
        state.set_button(Button::Cross, true);
        state.set_button(Button::Ps, true);
        assert!(state.is_pressed(Button::Cross) && state.is_pressed(Button::Ps));
        state.set_button(Button::Cross, false);
        assert!(!state.is_pressed(Button::Cross) && state.is_pressed(Button::Ps));
    }
}
