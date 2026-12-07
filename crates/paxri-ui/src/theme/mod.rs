//! Appearance shared by every workspace connected to this node.
pub mod fonts;
mod typography;
pub use typography::{TextRole, TypographyExt};
mod zoom;
pub use zoom::Zoom;
mod palette;
pub use palette::{DARK, LIGHT};
pub use palette::{Palette, TerminalPalette};
pub use paxri_config::gui::{
    Appearance, CursorShape, GuiSettings, TerminalAppearance, TerminalScheme,
};

use gpui::{App, Edges, Global, Pixels, Window, WindowAppearance, px};

pub const SPACE_1: Pixels = px(4.);
pub const SPACE_2: Pixels = px(8.);
pub const SPACE_3: Pixels = px(12.);
pub const SPACE_4: Pixels = px(16.);
pub const BUTTON_HEIGHT: Pixels = px(if cfg!(target_os = "android") {
    34.
} else {
    32.
});

/// Base corner radius token in logical pixels; all UI radii derive from this scale.
pub const RADIUS: f32 = 8.;
pub const RADIUS_SM: Pixels = px(RADIUS * 0.5);
pub const RADIUS_MD: Pixels = px(RADIUS);
pub const RADIUS_LG: Pixels = px(RADIUS * 1.5);
pub const RADIUS_XL: Pixels = px(RADIUS * 2.);

pub const BADGE_RADIUS: Pixels = RADIUS_SM;
pub const CONTROL_RADIUS: Pixels = RADIUS_MD;
pub const PANEL_RADIUS: Pixels = RADIUS_LG;
/// Inner corner radius for flush rows inside a `1px`-bordered `PANEL_RADIUS` card.
pub const CARD_INNER_RADIUS: Pixels = px(RADIUS * 1.5 - 1.);

#[derive(Default)]
pub struct Preferences(GuiSettings);
impl Global for Preferences {}

#[derive(Clone, Copy, Default, PartialEq)]
struct SafeArea(Edges<Pixels>);
impl Global for SafeArea {}

pub fn safe_area(cx: &App) -> Edges<Pixels> {
    cx.try_global::<SafeArea>()
        .map(|area| area.0)
        .unwrap_or_default()
}

pub fn set_safe_area(insets: Edges<Pixels>, cx: &mut App) {
    if safe_area(cx) != insets {
        cx.set_global(SafeArea(insets));
    }
}

pub fn current(cx: &App) -> GuiSettings {
    cx.global::<Preferences>().0.clone()
}

pub fn terminal_zoom(cx: &App) -> f32 {
    cx.global::<Preferences>().0.terminal.zoom.unwrap_or(1.)
}

pub fn terminal_controls(cx: &App) -> &paxri_config::shortcuts::TerminalControls {
    &cx.global::<Preferences>().0.controls
}

pub fn install(settings: GuiSettings, cx: &mut App) {
    cx.set_global(Preferences(settings));
}

pub fn apply(settings: GuiSettings, cx: &mut App) {
    if current(cx) != settings {
        cx.set_global(Preferences(settings));
        cx.refresh_windows();
    }
}

pub fn resolve(mode: Appearance, system: WindowAppearance) -> &'static Palette {
    match (mode, system) {
        (Appearance::Dark, _)
        | (Appearance::System, WindowAppearance::Dark | WindowAppearance::VibrantDark) => {
            &palette::DARK
        }
        _ => &palette::LIGHT,
    }
}

pub fn terminal_palette(scheme: TerminalScheme, app: &Palette) -> &TerminalPalette {
    match scheme {
        TerminalScheme::FollowApp => &app.terminal,
        TerminalScheme::Light => &palette::LIGHT.terminal,
        TerminalScheme::Dark => &palette::DARK.terminal,
        TerminalScheme::Midnight => &palette::MIDNIGHT,
    }
}

pub fn palette(window: &Window, cx: &App) -> &'static Palette {
    resolve(cx.global::<Preferences>().0.appearance, window.appearance())
}

pub fn observe(window: &Window) {
    window
        .observe_window_appearance(|window, cx| {
            if current(cx).appearance == Appearance::System {
                window.refresh();
            }
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    #[test]
    fn explicit_and_system_modes_resolve_both_native_appearances() {
        use WindowAppearance::*;
        for (system, palette) in [
            (Light, &palette::LIGHT),
            (VibrantLight, &palette::LIGHT),
            (Dark, &palette::DARK),
            (VibrantDark, &palette::DARK),
        ] {
            assert!(ptr::eq(resolve(Appearance::System, system), palette));
            assert!(ptr::eq(resolve(Appearance::Dark, system), &palette::DARK));
            assert!(ptr::eq(resolve(Appearance::Light, system), &palette::LIGHT));
        }
    }

    #[test]
    fn radius_scale_and_card_inner_radius_derive_from_base_token() {
        assert!(RADIUS_SM < RADIUS_MD);
        assert!(RADIUS_MD < RADIUS_LG);
        assert!(RADIUS_LG < RADIUS_XL);
        assert_eq!(BADGE_RADIUS, RADIUS_SM);
        assert_eq!(CONTROL_RADIUS, RADIUS_MD);
        assert_eq!(PANEL_RADIUS, RADIUS_LG);
        assert_eq!(CARD_INNER_RADIUS, PANEL_RADIUS - px(1.));
    }
}
