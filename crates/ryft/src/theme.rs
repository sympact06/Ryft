use std::rc::Rc;

use gpui_kit::component::{Theme, ThemeRegistry};
use gpui_kit::{App, Hsla, Window, WindowAppearance, px, rgb};
use ryft_config::{Appearance, Settings};

use crate::ResultExt as _;

const DARK_THEME: &str = "Ryft Dark";
const LIGHT_THEME: &str = "Ryft Light";

/// Graph lane palette. Lane colors identify a line of history rather than a UI
/// role, so they don't come from the theme.
pub const LANE_COLORS: [u32; 8] = [
    0x7B61FF, 0x2EC4B6, 0xF2994A, 0xEB5A92, 0x4CA7F5, 0xA3D65C, 0xF2C94C, 0xE5484D,
];

pub fn lane_color(index: u8) -> Hsla {
    rgb(LANE_COLORS[index as usize % LANE_COLORS.len()]).into()
}

pub fn init(cx: &mut App) {
    ThemeRegistry::global_mut(cx)
        .load_themes_from_str(include_str!("../themes/ryft.json"))
        .log_err();
}

pub fn is_dark(appearance: Appearance, window: Option<&Window>, cx: &App) -> bool {
    match appearance {
        Appearance::Dark => true,
        Appearance::Light => false,
        Appearance::System => matches!(
            window.map_or_else(|| cx.window_appearance(), Window::appearance),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    }
}

pub fn apply(settings: &Settings, window: Option<&Window>, cx: &mut App) {
    let dark = is_dark(settings.appearance, window, cx);
    let name = if dark { DARK_THEME } else { LIGHT_THEME };
    let registry = ThemeRegistry::global(cx);
    let Some(config) = registry.themes().get(name).cloned() else {
        tracing::error!("theme {name} isn't registered");
        return;
    };
    // Ryft's theme files define UI colors only; syntax colors come from the
    // built-in theme of the same mode.
    let config = if config.highlight.is_none() {
        let fallback = if dark {
            registry.default_dark_theme()
        } else {
            registry.default_light_theme()
        };
        let mut config = (*config).clone();
        config.highlight = fallback.highlight.clone();
        Rc::new(config)
    } else {
        config
    };
    let font_size = px(settings.ui_font_size);
    Theme::update(cx, |theme| {
        theme.apply_config(&config);
        theme.font_size = font_size;
        // The kit keeps notifications 16 pixels below its own, lower title bar.
        theme.notification.margins.top = crate::workspace::TITLE_BAR_HEIGHT + px(16.);
    });
}
