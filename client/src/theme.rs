// SPDX-License-Identifier: AGPL-3.0-only
//! The design canvas's tokens ("串流客户端设计稿"): a dark graphite ground,
//! one blue accent, and status colors that also differ in lightness. Every
//! text color here passes 4.5:1 on every surface it is used on.

use gpui::{App, Hsla, rgb, rgba};
use gpui_component::{Theme, ThemeMode};

/// Fonts named explicitly: `.SystemUIFont` does not resolve on every Linux
/// desktop, and the fallback loses bold (docs/m0.md, appendix on GPUI).
pub const UI_FONT: &str = "Noto Sans CJK SC";
pub const MONO_FONT: &str = "Noto Sans Mono";

macro_rules! colors {
    ($($(#[$doc:meta])* $name:ident = $hex:expr;)*) => {
        $($(#[$doc])* pub fn $name() -> Hsla { rgb($hex).into() })*
    };
}

colors! {
    /// Window ground and content area.
    bg = 0x0E1115;
    sidebar = 0x12161B;
    card = 0x171C22;
    /// Buttons, icon tiles, chips on cards.
    raised = 0x1E242C;
    raised_hover = 0x252C35;
    /// Card borders.
    line = 0x232A33;
    /// Row dividers inside cards.
    divider = 0x222931;
    /// Button borders.
    line_strong = 0x2C343F;
    /// Input and select borders, switch tracks, unchecked radios. A control
    /// boundary, so it keeps 3:1 against every surface (3.07 on `raised`).
    field_line = 0x626F84;
    text = 0xE8EBEF;
    muted = 0xA3ACB8;
    subtle = 0x8E98A5;
    accent = 0x2F6AE0;
    accent_hover = 0x336FE6;
    accent_active = 0x2A5FCB;
    accent_text = 0x80AEFF;
    link_hover = 0xA9C8FF;
    /// Active sidebar item.
    accent_soft = 0x1A2538;
    /// Selected card or row.
    selected = 0x172338;
    selected_line = 0x23365A;
    /// The chosen row of a list inside a card (interpolation modes).
    row_on = 0x1A2130;
    segment_on = 0x2A3442;
    ok = 0x4CCB88;
    ok_bg = 0x13261C;
    ok_line = 0x1F4430;
    warn = 0xF2B84B;
    warn_text = 0xF4C86A;
    warn_bg = 0x2A2214;
    warn_line = 0x4A3A17;
    warn_raised = 0x3A2E14;
    warn_raised_line = 0x5A4719;
    /// A check that needs attention, inside the checks card.
    warn_row = 0x1C1A14;
    err = 0xF48484;
    err_bg = 0x2B181B;
    err_line = 0x4A2529;
    standby_bg = 0x1E2A3D;
    standby_text = 0x9DBEFF;
    dialog = 0x1A1F26;
    white = 0xFFFFFF;
}

pub fn scrim() -> Hsla {
    rgba(0x05070AB8).into()
}

/// Over a frozen game picture: dims it without hiding it.
pub fn scrim_soft() -> Hsla {
    rgba(0x05070A80).into()
}

/// The stream overlay's panels and badges (artboard "Overlay").
pub fn hud() -> Hsla {
    rgba(0x0C1014DB).into()
}

/// Installs the palette into gpui-component's theme, so its inputs, selects,
/// switches and notifications match the hand-built parts of the pages.
pub fn apply(cx: &mut App) {
    // Switching mode loads that mode's registered theme over the colors, so
    // switch first and edit in a second update (see `Theme::update`).
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |t| {
        t.font_family = UI_FONT.into();
        t.mono_font_family = MONO_FONT.into();
        t.radius = gpui::px(8.);
        t.radius_lg = gpui::px(12.);
        t.shadow = false;
        let c = &mut t.colors;
        c.background = bg();
        c.foreground = text();
        c.border = line_strong();
        c.input = field_line();
        c.ring = accent();
        c.caret = text();
        c.selection = rgba(0x2F6AE066).into();
        c.link = accent_text();
        c.link_hover = link_hover();
        c.link_active = accent_text();
        c.primary = accent();
        c.primary_hover = accent_hover();
        c.primary_active = accent_active();
        c.primary_foreground = white();
        c.secondary = raised();
        c.secondary_hover = raised_hover();
        c.secondary_active = segment_on();
        c.secondary_foreground = text();
        c.muted = raised();
        c.muted_foreground = muted();
        c.accent = raised_hover();
        c.accent_foreground = text();
        c.popover = dialog();
        c.popover_foreground = text();
        c.overlay = scrim();
        c.button = raised();
        c.button_hover = raised_hover();
        c.button_active = segment_on();
        c.button_foreground = text();
        c.button_primary = accent();
        c.button_primary_hover = accent_hover();
        c.button_primary_active = accent_active();
        c.button_primary_foreground = white();
        c.button_secondary = raised();
        c.button_secondary_hover = raised_hover();
        c.button_secondary_active = segment_on();
        c.button_secondary_foreground = text();
        c.button_danger = err_bg();
        c.button_danger_hover = rgb(0x351D21).into();
        c.button_danger_active = err_line();
        c.button_danger_foreground = err();
        c.list = card();
        c.list_hover = raised();
        c.list_active = selected();
        c.list_active_border = accent();
        c.switch = field_line();
        c.switch_thumb = white();
        c.success = ok();
        c.success_foreground = bg();
        c.warning = warn();
        c.warning_foreground = bg();
        c.danger = err();
        c.danger_foreground = bg();
        c.info = accent_text();
        c.info_foreground = bg();
        c.scrollbar = gpui::transparent_black();
        c.scrollbar_thumb = rgba(0xFFFFFF33).into();
        c.scrollbar_thumb_hover = rgba(0xFFFFFF55).into();
        c.sidebar = sidebar();
        c.sidebar_foreground = text();
        c.sidebar_border = divider();
        c.sidebar_accent = accent_soft();
        c.sidebar_accent_foreground = text();
        c.sidebar_primary = accent();
        c.sidebar_primary_foreground = white();
    });
}
