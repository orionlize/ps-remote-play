// SPDX-License-Identifier: AGPL-3.0-only
//! Building blocks shared by the pages, drawn to the design canvas's specs.

use std::ops::Range;

use gpui::{
    AnyElement, App, ClickEvent, Div, ElementId, FontWeight, HighlightStyle, Hsla, IntoElement,
    ParentElement, SharedString, Stateful, Styled, StyledText, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Icon, IconName, Sizable as _, h_flex, v_flex};

use crate::theme as t;

pub fn page_title(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(22.))
        .line_height(px(30.))
        .font_weight(FontWeight::BOLD)
        .child(text.into())
}

pub fn section_title(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(15.))
        .line_height(px(22.))
        .font_weight(FontWeight::BOLD)
        .child(text.into())
}

pub fn muted(text: impl Into<SharedString>) -> Div {
    div().text_color(t::muted()).child(text.into())
}

pub fn small(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(13.))
        .line_height(px(20.))
        .text_color(t::muted())
        .child(text.into())
}

/// The 12 px grey caption over a value.
pub fn caption(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(12.))
        .line_height(px(16.))
        .text_color(t::subtle())
        .child(text.into())
}

pub fn mono(text: impl Into<SharedString>) -> Div {
    div()
        .font_family(t::MONO_FONT)
        .text_size(px(13.))
        .child(text.into())
}

/// A paragraph whose runs differ in color or weight, wrapping as one text
/// ("**Wi-Fi 省电模式已开启** · 网卡会间歇休眠…"). Runs without a style take
/// the surrounding text style.
#[derive(Default)]
pub struct Rich {
    text: String,
    runs: Vec<(Range<usize>, HighlightStyle)>,
}

impl Rich {
    pub fn new() -> Rich {
        Rich::default()
    }

    pub fn plain(mut self, s: &str) -> Rich {
        self.text.push_str(s);
        self
    }

    fn styled(mut self, s: &str, style: HighlightStyle) -> Rich {
        let start = self.text.len();
        self.text.push_str(s);
        self.runs.push((start..self.text.len(), style));
        self
    }

    pub fn color(self, s: &str, color: Hsla) -> Rich {
        self.styled(
            s,
            HighlightStyle {
                color: Some(color),
                ..Default::default()
            },
        )
    }

    /// The medium-weight lead of a banner.
    pub fn strong(self, s: &str, color: Hsla) -> Rich {
        self.styled(
            s,
            HighlightStyle {
                color: Some(color),
                font_weight: Some(FontWeight::MEDIUM),
                ..Default::default()
            },
        )
    }

    pub fn bold(self, s: &str, color: Hsla) -> Rich {
        self.styled(
            s,
            HighlightStyle {
                color: Some(color),
                font_weight: Some(FontWeight::BOLD),
                ..Default::default()
            },
        )
    }
}

impl IntoElement for Rich {
    type Element = StyledText;

    fn into_element(self) -> StyledText {
        StyledText::new(self.text).with_highlights(self.runs)
    }
}

pub fn card() -> Div {
    v_flex()
        .bg(t::card())
        .border_1()
        .border_color(t::line())
        .rounded(px(12.))
}

/// A card's inner panel (the three cells under the host header).
pub fn well() -> Div {
    v_flex()
        .gap(px(6.))
        .px(px(16.))
        .py(px(14.))
        .bg(t::sidebar())
        .border_1()
        .border_color(t::divider())
        .rounded(px(10.))
}

pub fn icon(name: impl Into<Icon>, size: f32, color: Hsla) -> Icon {
    Icon::new(name).size(px(size)).text_color(color)
}

/// A square tile holding an icon, in front of a host or device name.
pub fn icon_tile(name: impl Into<Icon>, size: f32, fg: Hsla) -> Div {
    let icon_size = (size * 0.5).round();
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded(px(size / 4.))
        .bg(t::raised())
        .child(icon(name, icon_size, fg))
}

/// The app mark: four rising bars on the accent. A placeholder until the
/// project has a name and an icon (they must not use Sony's marks).
pub fn app_mark(size: f32) -> Div {
    let bar = |h: f32| {
        div()
            .w(px(size * 0.09))
            .h(px(size * h))
            .rounded(px(1.))
            .bg(t::white())
    };
    h_flex()
        .flex_none()
        .size(px(size))
        .rounded(px(size / 4.))
        .bg(t::accent())
        .items_end()
        .justify_center()
        .gap(px(size * 0.07))
        .pb(px(size * 0.22))
        .child(bar(0.14))
        .child(bar(0.26))
        .child(bar(0.38))
        .child(bar(0.5))
}

/// A pill with a dot, for a power state.
pub fn chip(label: impl Into<SharedString>, fg: Hsla, bg: Hsla) -> Div {
    h_flex()
        .flex_none()
        .gap(px(6.))
        .h(px(24.))
        .px(px(10.))
        .rounded_full()
        .bg(bg)
        .text_color(fg)
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .child(div().size(px(6.)).rounded_full().bg(fg))
        .child(label.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Warn,
    Error,
    Ok,
    Info,
    Neutral,
}

impl Tone {
    /// Foreground, background, border.
    pub fn colors(self) -> (Hsla, Hsla, Hsla) {
        match self {
            Tone::Warn => (t::warn(), t::warn_bg(), t::warn_line()),
            Tone::Error => (t::err(), t::err_bg(), t::err_line()),
            Tone::Ok => (t::ok(), t::ok_bg(), t::ok_line()),
            Tone::Info => (t::accent_text(), t::selected(), t::selected_line()),
            Tone::Neutral => (t::muted(), t::raised(), t::line_strong()),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Tone::Warn => IconName::TriangleAlert,
            Tone::Error => IconName::CircleAlert,
            Tone::Ok => IconName::Check,
            Tone::Info | Tone::Neutral => IconName::Info,
        }
    }
}

/// A tinted box: an icon in the tone's color, a paragraph, and optionally an
/// action on the right.
pub fn notice(
    tone: Tone,
    icon_name: impl Into<Icon>,
    content: impl IntoElement,
    action: Option<AnyElement>,
) -> Div {
    let (fg, bg, border) = tone.colors();
    let one_line = action.is_some();
    h_flex()
        .flex_wrap()
        .when(!one_line, |d| d.items_start())
        .gap_x(px(12.))
        .gap_y(px(10.))
        .px(px(16.))
        .py(px(12.))
        .rounded(px(10.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .child(
            div()
                .flex_none()
                .when(!one_line, |d| d.mt(px(2.)))
                .child(icon(icon_name, 18., fg)),
        )
        .child(div().flex_1().min_w(px(240.)).child(content))
        .children(action)
}

/// A notice whose `title` leads the paragraph in the tone's color.
pub fn banner(tone: Tone, title: Option<&str>, body: &str, action: Option<AnyElement>) -> Div {
    let (fg, _, _) = tone.colors();
    let mut text = Rich::new();
    if let Some(title) = title {
        text = text.strong(title, fg);
    }
    notice(tone, tone.icon(), text.plain(body), action)
}

/// Lets the headless tests find an element by its id ("connect-0"). A no-op
/// outside tests; the string is only built when a test asks.
fn selector(id: &ElementId) -> impl FnOnce() -> String + use<> {
    let id = id.clone();
    move || id.to_string()
}

/// A button whose id doubles as its test selector.
fn button(id: impl Into<ElementId>) -> Button {
    let id = id.into();
    Button::new(id.clone()).debug_selector(selector(&id))
}

/// The primary call to action (40 px).
pub fn primary_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    button(id)
        .primary()
        .label(label)
        .h(px(40.))
        .px(px(18.))
}

/// The everyday secondary button (36 px).
pub fn secondary_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    button(id).label(label).h(px(36.)).px(px(14.))
}

/// A destructive action, such as deleting a pairing.
pub fn danger_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    button(id).danger().label(label).h(px(36.)).px(px(16.))
}

/// A square button with only an icon; the tooltip names it.
pub fn icon_button(id: impl Into<ElementId>, icon: impl Into<Icon>, tip: &'static str) -> Button {
    button(id)
        .icon(icon)
        .ghost()
        .tooltip(tip)
        .accessibility_label(tip)
}

/// A smaller button inside a warning banner.
pub fn warn_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    button(id)
        .label(label)
        .h(px(32.))
        .px(px(12.))
        .bg(t::warn_raised())
        .border_1()
        .border_color(t::warn_raised_line())
        .text_color(t::warn_text())
}

/// A row of choices, one selected (presets, frame rate, overlay level).
pub fn segmented(
    id: impl Into<SharedString>,
    labels: &[&'static str],
    selected: usize,
    on_pick: impl Fn(&usize, &mut Window, &mut App) + 'static,
) -> Div {
    let id: SharedString = id.into();
    let on_pick = std::rc::Rc::new(on_pick);
    h_flex()
        .gap(px(2.))
        .p(px(3.))
        .rounded(px(9.))
        .bg(t::bg())
        .border_1()
        .border_color(t::line_strong())
        .children(labels.iter().enumerate().map(|(i, label)| {
            let on = i == selected;
            let on_pick = on_pick.clone();
            let item = ElementId::NamedInteger(id.clone(), i as u64);
            div()
                .debug_selector(selector(&item))
                .id(item)
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .h(px(30.))
                .px(px(6.))
                .rounded(px(7.))
                .text_size(px(13.))
                .whitespace_nowrap()
                .cursor_pointer()
                .when(on, |d| {
                    d.bg(t::segment_on())
                        .text_color(t::text())
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!on, |d| {
                    d.text_color(t::muted())
                        .hover(|s| s.bg(t::raised()).text_color(t::text()))
                })
                .on_click(move |_, window, cx| on_pick(&i, window, cx))
                .child(*label)
        }))
}

/// The ring of a hand-built radio row (presets' interpolation list, pairing).
pub fn radio_dot(on: bool) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(18.))
        .rounded_full()
        .when(on, |d| {
            d.bg(t::accent())
                .child(div().size(px(8.)).rounded_full().bg(t::bg()))
        })
        .when(!on, |d| d.bg(t::bg()).border_2().border_color(t::field_line()))
}

/// A settings row: title and description on the left, control on the right.
pub fn setting_row(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    control: impl IntoElement,
) -> Div {
    h_flex()
        .flex_wrap()
        .gap_x(px(24.))
        .gap_y(px(8.))
        .px(px(20.))
        .py(px(14.))
        .border_t_1()
        .border_color(t::divider())
        .child(
            v_flex()
                .flex_1()
                .min_w(px(280.))
                .child(div().font_weight(FontWeight::MEDIUM).child(title.into()))
                .child(small(description)),
        )
        .child(div().w(px(240.)).child(control))
}

/// A card with a title row, holding `setting_row`s.
pub fn settings_card(title: impl Into<SharedString>) -> Div {
    card()
        .overflow_hidden()
        .child(div().px(px(20.)).py(px(16.)).child(section_title(title)))
}

/// A section title with its step number ("① 选择主机").
pub fn step_title(n: u32, text: impl Into<SharedString>) -> Div {
    h_flex()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(22.))
                .rounded_full()
                .bg(t::accent_soft())
                .text_color(t::accent_text())
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .child(n.to_string()),
        )
        .child(section_title(text))
}

/// A keycap.
pub fn kbd(key: &'static str) -> Div {
    div()
        .flex_none()
        .px(px(7.))
        .rounded(px(5.))
        .bg(t::raised())
        .border_1()
        .border_color(t::field_line())
        .font_family(t::MONO_FONT)
        .text_size(px(12.))
        .line_height(px(20.))
        .text_color(t::text())
        .child(key)
}

/// The shortcuts that open the stream menu: Esc, or Ctrl+Alt+M.
pub const MENU_KEYS: [&str; 3] = ["Ctrl", "Alt", "M"];

pub fn menu_keys() -> Div {
    h_flex()
        .flex_none()
        .gap(px(4.))
        .child(kbd("Esc"))
        .child(div().px(px(2.)).child("或"))
        .children(MENU_KEYS.map(kbd))
}

/// A bulleted list in a well (what the diagnostics bundle holds).
pub fn bullets<S: Into<SharedString> + Clone>(items: &[S]) -> Div {
    v_flex()
        .mt(px(6.))
        .text_size(px(13.))
        .line_height(px(22.))
        .children(items.iter().map(|item| {
            h_flex()
                .items_start()
                .gap(px(8.))
                .child(div().flex_none().text_color(t::subtle()).child("•"))
                .child(div().flex_1().min_w_0().child(item.clone().into()))
        }))
}

/// The bold title and grey line at the top of a dialog, after its icon.
pub fn dialog_header(
    tile: Div,
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
) -> Div {
    h_flex()
        .items_start()
        .gap(px(14.))
        .child(tile)
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_size(px(17.))
                        .line_height(px(24.))
                        .font_weight(FontWeight::BOLD)
                        .child(title.into()),
                )
                .child(small(subtitle)),
        )
}

/// A device on the tailnet, in a dialog (who holds the console).
pub fn device_row(
    name: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    status: Option<Div>,
) -> Div {
    h_flex()
        .gap(px(12.))
        .px(px(14.))
        .py(px(10.))
        .rounded(px(10.))
        .bg(t::sidebar())
        .border_1()
        .border_color(t::divider())
        .child(icon(gpui_kit_assets::IconName::Monitor, 18., t::muted()))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().font_weight(FontWeight::MEDIUM).child(name.into()))
                .child(small(detail)),
        )
        .children(status)
}

/// A spinner and what is happening, in place of a dialog's buttons.
pub fn busy_row(text: impl Into<SharedString>) -> Div {
    h_flex()
        .gap(px(10.))
        .h(px(36.))
        .text_color(t::muted())
        .child(
            gpui_component::spinner::Spinner::new()
                .icon(IconName::LoaderCircle)
                .color(t::accent_text())
                .with_size(gpui_component::Size::Size(px(18.))),
        )
        .child(text.into())
}

/// A coloured dot and its label in the text color (卡顿 / 断线, 在线).
pub fn dot_label(label: impl Into<SharedString>, dot: Hsla) -> Div {
    h_flex()
        .flex_none()
        .gap(px(6.))
        .child(div().size(px(8.)).rounded_full().bg(dot))
        .child(label.into())
}

/// A one-line command with a copy button (Wi-Fi power saving, Tailscale).
pub fn command_line(
    id: impl Into<ElementId>,
    command: impl Into<SharedString>,
    on_copy: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    h_flex()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .px(px(12.))
                .py(px(7.))
                .rounded(px(8.))
                .bg(t::bg())
                .border_1()
                .border_color(t::field_line())
                .overflow_hidden()
                .whitespace_nowrap()
                .child(mono(command)),
        )
        .child(
            button(id)
                .icon(IconName::Copy)
                .accessibility_label("复制命令")
                .tooltip("复制命令")
                .size(px(36.))
                .on_click(on_copy),
        )
}

/// A clickable run of text in the link color.
pub fn link(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    let id = id.into();
    div()
        .debug_selector(selector(&id))
        .id(id)
        .flex_none()
        .text_color(t::accent_text())
        .cursor_pointer()
        .hover(|s| s.text_color(t::link_hover()))
        .child(label.into())
}

/// Two-line value with a caption (gateway card).
pub fn stat(label: impl Into<SharedString>, value: impl Into<SharedString>, color: Hsla) -> Div {
    v_flex().child(caption(label)).child(
        div()
            .mt(px(2.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color)
            .child(value.into()),
    )
}

/// A centred dialog over a scrim, at most `width` wide. Clicks on the scrim
/// call `on_dismiss`.
pub fn dialog(
    id: impl Into<ElementId>,
    width: f32,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    content: impl IntoElement,
) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p(px(16.))
        .bg(t::scrim())
        .occlude()
        .on_click(on_dismiss)
        .child(
            v_flex()
                .id("dialog-body")
                .w_full()
                .max_w(px(width))
                .gap(px(12.))
                .p(px(24.))
                .rounded(px(14.))
                .bg(t::dialog())
                .border_1()
                .border_color(t::line_strong())
                .occlude()
                // Keep clicks inside from reaching the scrim.
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(content),
        )
}
