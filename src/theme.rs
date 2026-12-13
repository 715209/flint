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
    pub shadow: Color,
}

impl Palette {
    pub fn new(config: &Config) -> Self {
        let accent = parse_hex(&config.accent).unwrap_or(Color::from_rgb8(0x7f, 0xc8, 0xff));
        let mut palette = match config.theme {
            ThemeMode::Dark => Self {
                panel: Color::from_rgb8(0x1c, 0x1c, 0x1e),
                border: Color::from_rgb8(0x3a, 0x3a, 0x3d),
                divider: Color::from_rgb8(0x30, 0x30, 0x33),
                text: Color::from_rgb8(0xec, 0xec, 0xec),
                selected: Color::from_rgb8(0x2c, 0x2c, 0x30),
                accent_text: accent,
                accent,
                shadow: Color::from_rgba(0.0, 0.0, 0.0, 0.45),
            },
            ThemeMode::Light => Self {
                panel: Color::from_rgb8(0xfb, 0xfb, 0xfb),
                border: Color::from_rgb8(0xc8, 0xc8, 0xc8),
                divider: Color::from_rgb8(0xe0, 0xe0, 0xe0),
                text: Color::from_rgb8(0x1b, 0x1b, 0x1b),
                selected: Color::from_rgb8(0xe8, 0xe8, 0xea),
                accent_text: Color::from_rgb(accent.r * 0.55, accent.g * 0.55, accent.b * 0.55),
                accent,
                shadow: Color::from_rgba(0.0, 0.0, 0.0, 0.18),
            },
        };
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
            &mut self.shadow,
        ] {
            color.a *= alpha;
        }
        self
    }

    /// Text color at reduced emphasis.
    pub fn dim(&self, alpha: f32) -> Color {
        Color {
            a: alpha,
            ..self.text
        }
    }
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
