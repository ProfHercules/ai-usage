use rune::{Color, TextStyle, color::hex, oklch};
use rune_kit::{Kit, PaletteFocus, PaletteSeed};

use crate::usage::settings::ThemePreset;
use crate::usage::types::UsageProviderKind;

pub const fn provider_palette_index(provider: UsageProviderKind) -> usize {
    match provider {
        UsageProviderKind::Claude => 0,
        UsageProviderKind::Antigravity => 1,
        UsageProviderKind::Codex => 2,
        UsageProviderKind::OpenCode => 3,
        UsageProviderKind::Grok => 4,
        UsageProviderKind::Pi => 5,
        UsageProviderKind::Muse => 6,
        UsageProviderKind::Cursor => 7,
    }
}

#[allow(dead_code)]
pub struct UsageTheme {
    pub preset: ThemePreset,
    pub is_dark: bool,
    pub kit: Kit,
    pub canvas: Color,
    pub header_bg: Color,
    pub surface: Color,
    pub surface_raised: Color,
    pub surface_tooltip: Color,
    pub text: Color,
    pub text_muted: Color,
    pub text_faint: Color,
    pub border: Color,
    pub border_subtle: Color,
    pub gridline: Color,
    pub seg_track: Color,
    pub seg_active: Color,
    pub seg_border: Color,
    pub row_hover: Color,
    pub accent: Color,
    pub provider_palette: Option<[Color; 8]>,
}

impl UsageTheme {
    pub fn build(preset: ThemePreset) -> Self {
        match preset {
            ThemePreset::IrisDark => {
                // Exact T3 Code Iris Dark theme (matches screenshot)
                let canvas = oklch(0.205, 0.028, 293.7);
                let text = oklch(0.985, 0.008, 325.6);
                let text_muted = oklch(0.640, 0.016, 304.2);
                let text_faint = oklch(0.510, 0.018, 302.0);
                let accent = oklch(0.672, 0.169, 293.9);
                let border = oklch(0.355, 0.042, 295.9).alpha(0.55);
                let border_subtle = oklch(0.355, 0.042, 295.9).alpha(0.30);
                let seg_track = oklch(0.258, 0.040, 294.2);
                let seg_active = oklch(0.340, 0.058, 294.2);
                let seg_border = oklch(0.420, 0.062, 295.0).alpha(0.45);
                let surface = oklch(0.235, 0.032, 294.0);
                let surface_raised = oklch(0.275, 0.036, 295.0);
                let surface_tooltip = oklch(0.180, 0.026, 294.0).alpha(0.94);

                let mut kit = Kit::from_palette_focus(
                    PaletteSeed {
                        bg: canvas,
                        fg: text,
                        accent,
                    },
                    PaletteFocus::Accent,
                );
                kit.c.layer_01 = surface;
                kit.c.layer_02 = surface_raised;
                kit.c.text_muted = text_muted;
                kit.c.text_faint = text_faint;
                kit.c.border_base = border;
                kit.c.border_muted = border_subtle;

                Self {
                    preset,
                    is_dark: true,
                    kit,
                    canvas,
                    header_bg: oklch(0.215, 0.030, 293.7),
                    surface,
                    surface_raised,
                    surface_tooltip,
                    text,
                    text_muted,
                    text_faint,
                    border,
                    border_subtle,
                    gridline: text.alpha(0.08),
                    seg_track,
                    seg_active,
                    seg_border,
                    row_hover: text.alpha(0.045),
                    accent,
                    provider_palette: None,
                }
            }
            ThemePreset::T3ChatDark => {
                let canvas = oklch(0.228, 0.020, 307.5);
                let text = oklch(0.981, 0.004, 301.4);
                let text_muted = oklch(0.710, 0.022, 322.0);
                let text_faint = oklch(0.550, 0.022, 314.0);
                let accent = oklch(0.592, 0.218, 0.58);
                let border = oklch(0.320, 0.024, 308.0).alpha(0.65);
                let border_subtle = oklch(0.320, 0.024, 308.0).alpha(0.35);
                let seg_track = oklch(0.268, 0.024, 310.0);
                let seg_active = oklch(0.345, 0.034, 310.0);
                let seg_border = oklch(0.420, 0.035, 310.0).alpha(0.45);
                let surface = oklch(0.258, 0.020, 311.8);
                let surface_raised = oklch(0.290, 0.024, 310.0);
                let surface_tooltip = oklch(0.175, 0.018, 312.0).alpha(0.95);

                let mut kit = Kit::from_palette_focus(
                    PaletteSeed {
                        bg: canvas,
                        fg: text,
                        accent,
                    },
                    PaletteFocus::Accent,
                );
                kit.c.layer_01 = surface;
                kit.c.layer_02 = surface_raised;
                kit.c.text_muted = text_muted;
                kit.c.text_faint = text_faint;
                kit.c.border_base = border;
                kit.c.border_muted = border_subtle;

                Self {
                    preset,
                    is_dark: true,
                    kit,
                    canvas,
                    header_bg: oklch(0.236, 0.020, 308.0),
                    surface,
                    surface_raised,
                    surface_tooltip,
                    text,
                    text_muted,
                    text_faint,
                    border,
                    border_subtle,
                    gridline: text.alpha(0.08),
                    seg_track,
                    seg_active,
                    seg_border,
                    row_hover: text.alpha(0.045),
                    accent,
                    provider_palette: None,
                }
            }
            ThemePreset::Dark => {
                let canvas = hex("#0a0a0a").unwrap();
                let text = hex("#f4f4f5").unwrap();
                let text_muted = hex("#a1a1aa").unwrap();
                let text_faint = hex("#71717a").unwrap();
                let accent = hex("#60a5fa").unwrap();
                let border = Color::WHITE.alpha(0.12);
                let border_subtle = Color::WHITE.alpha(0.07);
                let seg_track = hex("#18181b").unwrap();
                let seg_active = hex("#27272a").unwrap();
                let seg_border = Color::WHITE.alpha(0.14);
                let surface = hex("#141416").unwrap();
                let surface_raised = hex("#1c1c20").unwrap();
                let surface_tooltip = hex("#121214").unwrap().alpha(0.95);

                let mut kit = Kit::from_palette_focus(
                    PaletteSeed {
                        bg: canvas,
                        fg: text,
                        accent,
                    },
                    PaletteFocus::Blue,
                );
                kit.c.layer_01 = surface;
                kit.c.layer_02 = surface_raised;
                kit.c.text_muted = text_muted;
                kit.c.text_faint = text_faint;

                Self {
                    preset,
                    is_dark: true,
                    kit,
                    canvas,
                    header_bg: hex("#0e0e10").unwrap(),
                    surface,
                    surface_raised,
                    surface_tooltip,
                    text,
                    text_muted,
                    text_faint,
                    border,
                    border_subtle,
                    gridline: Color::WHITE.alpha(0.08),
                    seg_track,
                    seg_active,
                    seg_border,
                    row_hover: Color::WHITE.alpha(0.04),
                    accent,
                    provider_palette: None,
                }
            }
            ThemePreset::Light => {
                let canvas = hex("#fcfcfc").unwrap();
                let text = hex("#18181b").unwrap();
                let text_muted = hex("#71717a").unwrap();
                let text_faint = hex("#a1a1aa").unwrap();
                let accent = hex("#1b4ed8").unwrap();
                let border = hex("#e4e4e7").unwrap();
                let border_subtle = hex("#f0f0f2").unwrap();
                let seg_track = hex("#f4f4f5").unwrap();
                let seg_active = Color::WHITE;
                let seg_border = hex("#e4e4e7").unwrap();
                let surface = Color::WHITE;
                let surface_raised = hex("#fafafa").unwrap();
                let surface_tooltip = Color::WHITE.alpha(0.96);

                let mut kit = Kit::from_palette_focus(
                    PaletteSeed {
                        bg: canvas,
                        fg: text,
                        accent,
                    },
                    PaletteFocus::Blue,
                );
                kit.c.layer_01 = surface;
                kit.c.layer_02 = surface_raised;
                kit.c.text_muted = text_muted;
                kit.c.text_faint = text_faint;

                Self {
                    preset,
                    is_dark: false,
                    kit,
                    canvas,
                    header_bg: hex("#fcfcfc").unwrap(),
                    surface,
                    surface_raised,
                    surface_tooltip,
                    text,
                    text_muted,
                    text_faint,
                    border,
                    border_subtle,
                    gridline: Color::BLACK.alpha(0.08),
                    seg_track,
                    seg_active,
                    seg_border,
                    row_hover: Color::BLACK.alpha(0.035),
                    accent,
                    provider_palette: None,
                }
            }
        }
    }

    pub fn provider_color(&self, provider: UsageProviderKind) -> Color {
        if let Some(ref palette) = self.provider_palette {
            return palette[provider_palette_index(provider)];
        }
        match provider {
            UsageProviderKind::Claude => hex("#d97757").unwrap(),
            UsageProviderKind::Antigravity => hex("#8c7bd1").unwrap(),
            UsageProviderKind::Codex => {
                if self.is_dark {
                    Color::WHITE
                } else {
                    hex("#18181b").unwrap()
                }
            }
            UsageProviderKind::OpenCode => hex("#5b9bbd").unwrap(),
            UsageProviderKind::Grok => self.text.alpha(0.72),
            UsageProviderKind::Pi => hex("#4d9f8a").unwrap(),
            UsageProviderKind::Muse => hex("#0866ff").unwrap(),
            UsageProviderKind::Cursor => hex("#8b8b8b").unwrap(),
        }
    }

    /// Mimics CSS `color-mix(in oklab, var(--foreground) percent%, var(--background))`.
    pub fn ink_mix(&self, percent: f32) -> Color {
        let t = (percent / 100.0).clamp(0.0, 1.0);
        let bg = self.canvas.to_oklab();
        let fg = self.text.to_oklab();
        Color::from_oklab([
            bg[0] + (fg[0] - bg[0]) * t,
            bg[1] + (fg[1] - bg[1]) * t,
            bg[2] + (fg[2] - bg[2]) * t,
            1.0,
        ])
    }
}

pub fn tnum(size: f32, weight: f32, lh: f32) -> TextStyle {
    TextStyle::new(size, weight).lh(lh).features("'tnum' 1")
}
