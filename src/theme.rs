//! Colors of the launcher, derived from the config.

use crate::config::{Config, ThemeMode};
use iced::Color;

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub panel: Color,
    pub border: Color,
    pub divider: Color,
    pub text: Color,
    pub selected: Color,
    /// Accent as used for text: darkened on the light theme to stay readable.
    pub accent_text: Color,
    pub accent: Color,
    /// A tile at rest: a faint lift off the panel instead of an outline.
    pub tile: Color,
    /// The wide, soft shadow under a panel.
    pub shadow: Color,
    /// The tight shadow that seats a panel on what is behind it.
    pub shadow_near: Color,
}

impl Palette {
    pub fn new(config: &Config) -> Self {
        let accent = parse_hex(&config.accent).unwrap_or(Color::from_rgb8(0x7f, 0xc8, 0xff));
        let mut palette = match config.theme {
            ThemeMode::Dark => Self {
                panel: Color::from_rgb8(0x1e, 0x1e, 0x21),
                border: Color::WHITE,
                divider: Color::WHITE,
                text: Color::from_rgb8(0xf2, 0xf2, 0xf4),
                selected: accent,
                accent_text: accent,
                accent,
                tile: Color::WHITE,
                shadow: Color::from_rgba(0.0, 0.0, 0.0, 0.40),
                shadow_near: Color::from_rgba(0.0, 0.0, 0.0, 0.30),
            },
            ThemeMode::Light => Self {
                panel: Color::from_rgb8(0xf8, 0xf8, 0xfa),
                border: Color::BLACK,
                divider: Color::BLACK,
                text: Color::from_rgb8(0x1b, 0x1b, 0x1d),
                selected: accent,
                accent_text: Color::from_rgb(accent.r * 0.55, accent.g * 0.55, accent.b * 0.55),
                accent,
                tile: Color::BLACK,
                shadow: Color::from_rgba(0.0, 0.0, 0.0, 0.18),
                shadow_near: Color::from_rgba(0.0, 0.0, 0.0, 0.12),
            },
        };
        // Tints are mixed into the panel color rather than drawn see-through on top of it:
        // translucent layers over a translucent panel blend too bright on some compositors.
        let (tile, selected, border, divider) = match config.theme {
            ThemeMode::Dark => (0.11, 0.30, 0.14, 0.08),
            ThemeMode::Light => (0.05, 0.24, 0.12, 0.07),
        };
        let panel = palette.panel;
        palette.tile = mix(panel, palette.tile, tile);
        palette.selected = mix(panel, palette.selected, selected);
        palette.border = mix(panel, palette.border, border);
        palette.divider = mix(panel, palette.divider, divider);
        // Only the panels are see-through; what is drawn on them stays solid.
        palette.panel.a = config.opacity.clamp(0.0, 1.0);
        palette
    }

    /// The palette with every color's opacity multiplied by `alpha`, for fading.
    pub fn faded(mut self, alpha: f32) -> Self {
        for color in [
            &mut self.panel,
            &mut self.border,
            &mut self.divider,
            &mut self.text,
            &mut self.selected,
            &mut self.accent_text,
            &mut self.accent,
            &mut self.tile,
            &mut self.shadow,
            &mut self.shadow_near,
        ] {
            color.a *= alpha;
        }
        self
    }

    /// Text that supports a title: details, the typed query when it is not the focus.
    pub fn secondary(&self) -> Color {
        self.dim(0.6)
    }

    /// Text that labels rather than informs: kinds, key hints, placeholders.
    pub fn tertiary(&self) -> Color {
        self.dim(0.38)
    }

    /// Text color at reduced emphasis.
    pub fn dim(&self, alpha: f32) -> Color {
        Color {
            a: alpha,
            ..self.text
        }
    }
}

fn mix(a: Color, b: Color, t: f32) -> Color {
    Color::from_rgb(
        a.r + (b.r - a.r) * t,
        a.g + (b.g - a.g) * t,
        a.b + (b.b - a.b) * t,
    )
}

fn parse_hex(s: &str) -> Option<Color> {
    let s = s.strip_prefix('#')?;
    if s.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(s, 16).ok()?;
    Some(Color::from_rgb8((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_panel_takes_the_configured_opacity() {
        let palette = Palette::new(&Config {
            opacity: 0.5,
            ..Config::default()
        });
        assert_eq!(palette.panel.a, 0.5);
        assert_eq!(palette.text.a, 1.0);
    }

    #[test]
    fn parses_hex_accent() {
        assert_eq!(
            parse_hex("#7fc8ff"),
            Some(Color::from_rgb8(0x7f, 0xc8, 0xff))
        );
        assert_eq!(parse_hex("7fc8ff"), None);
        assert_eq!(parse_hex("#fff"), None);
    }
}
