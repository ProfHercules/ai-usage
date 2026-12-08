use rune::{Color, El, Shadow, TextStyle, color::hex, row, text};
use rune_kit::{Kit, PaletteFocus, PaletteSeed};

use crate::usage::settings::ThemePreset;
use crate::usage::types::UsageProviderKind;

use super::glass::{ensure_contrast, wcag_contrast_ratio};

pub const fn provider_palette_index(provider: UsageProviderKind) -> usize {
    match provider {
        UsageProviderKind::Claude => 0,
        UsageProviderKind::Antigravity => 1,
        UsageProviderKind::Codex => 2,
        UsageProviderKind::OpenCode => 3,
        UsageProviderKind::Grok => 4,
        UsageProviderKind::Pi => 5,
        UsageProviderKind::Muse => 6,
    }
}

pub struct UsageTheme {
    pub is_dark: bool,
    pub increased_contrast: bool,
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
    pub control_border: Color,
    pub gridline: Color,
    pub seg_track: Color,
    pub seg_active: Color,
    pub seg_border: Color,
    pub seg_shadow: Option<Shadow>,
    pub row_hover: Color,
    pub row_selected: Color,
    pub accent: Color,
    pub focus_ring: Color,
    pub positive: Color,
    pub provider_palette: Option<[Color; 7]>,
}

/// Choose white or deep ink on `fill` using true WCAG contrast ratio (>= 4.5:1 when possible).
pub fn accessible_ink_on(fill: Color) -> Color {
    let white = Color::WHITE;
    let dark = hex("#111113").unwrap();
    if wcag_contrast_ratio(white, fill) >= wcag_contrast_ratio(dark, fill) {
        white
    } else {
        dark
    }
}

impl UsageTheme {
    pub fn build(preset: ThemePreset) -> Self {
        Self::resolve(preset, true)
    }

    pub fn resolve(preset: ThemePreset, system_dark: bool) -> Self {
        Self::resolve_with_system(preset, system_dark, false, None)
    }

    pub fn resolve_with_system(
        preset: ThemePreset,
        system_dark: bool,
        increased_contrast: bool,
        system_accent: Option<Color>,
    ) -> Self {
        let dark = match preset {
            ThemePreset::System => system_dark,
            ThemePreset::Light => false,
            ThemePreset::Dark | ThemePreset::IrisDark | ThemePreset::T3ChatDark => true,
        };
        if dark {
            Self::graphite_dark(increased_contrast, system_accent)
        } else {
            Self::graphite_light(increased_contrast, system_accent)
        }
    }

    fn graphite_dark(increased_contrast: bool, system_accent: Option<Color>) -> Self {
        let canvas = hex("#141415").unwrap();
        let header_bg = hex("#141415").unwrap();
        let surface = hex("#19191b").unwrap();
        let surface_raised = hex("#232325").unwrap();
        let surface_tooltip = hex("#1c1c1f").unwrap().alpha(0.98);
        let text = hex("#ededed").unwrap();
        let text_muted = if increased_contrast {
            hex("#c4c4ca").unwrap()
        } else {
            hex("#a8a8ae").unwrap()
        };
        let text_faint = if increased_contrast {
            hex("#b0b0b8").unwrap()
        } else {
            hex("#96969d").unwrap()
        };
        let accent = system_accent
            .filter(|&c| wcag_contrast_ratio(accessible_ink_on(c), c) >= 4.5)
            .unwrap_or_else(|| hex("#1f74de").unwrap());
        let focus_ring = ensure_contrast(
            system_accent.unwrap_or(accent),
            surface_raised,
            true,
            if increased_contrast { 5.6 } else { 4.6 },
        );
        let positive = hex("#4cc38a").unwrap();
        let border = text.alpha(if increased_contrast { 0.28 } else { 0.10 });
        let border_subtle = text.alpha(if increased_contrast { 0.18 } else { 0.06 });
        let control_border = text.alpha(if increased_contrast { 0.50 } else { 0.40 });
        let gridline = text.alpha(if increased_contrast { 0.14 } else { 0.06 });
        let seg_track = hex("#1b1b1d").unwrap();
        let seg_active = hex("#2a2a2d").unwrap();
        let seg_border = text.alpha(if increased_contrast { 0.30 } else { 0.12 });
        let row_hover = text.alpha(if increased_contrast { 0.09 } else { 0.05 });
        let row_selected = text.alpha(if increased_contrast { 0.14 } else { 0.09 });

        let mut kit = Kit::from_palette_focus(
            PaletteSeed {
                bg: canvas,
                fg: text,
                accent,
            },
            PaletteFocus::Custom(focus_ring),
        );
        kit.c.bg_base = hex("#111113").unwrap();
        kit.c.layer_01 = surface;
        kit.c.layer_02 = surface_raised;
        kit.c.surface_raised = surface;
        kit.c.scrim = Color::BLACK.alpha(0.50);
        kit.c.text_base = text;
        kit.c.text_strong = text;
        kit.c.text_muted = text_muted;
        kit.c.text_weak = text_muted;
        kit.c.text_faint = text_faint;
        kit.c.border_base = border;
        kit.c.border_muted = border_subtle;
        kit.c.border_strong = control_border;
        kit.c.hover = row_hover;
        kit.elevation = kit.elevation.with_input([Shadow {
            spread: 1.0,
            color: control_border,
            inset: true,
            ..Shadow::default()
        }]);

        Self {
            is_dark: true,
            increased_contrast,
            kit,
            canvas,
            header_bg,
            surface,
            surface_raised,
            surface_tooltip,
            text,
            text_muted,
            text_faint,
            border,
            border_subtle,
            control_border,
            gridline,
            seg_track,
            seg_active,
            seg_border,
            seg_shadow: None,
            row_hover,
            row_selected,
            accent,
            focus_ring,
            positive,
            provider_palette: None,
        }
    }

    fn graphite_light(increased_contrast: bool, system_accent: Option<Color>) -> Self {
        let canvas = hex("#fafafa").unwrap();
        let header_bg = hex("#fafafa").unwrap();
        let surface = hex("#ffffff").unwrap();
        let surface_raised = hex("#f0f0f2").unwrap();
        let surface_tooltip = hex("#ffffff").unwrap().alpha(0.98);
        let text = hex("#171717").unwrap();
        let text_muted = if increased_contrast {
            hex("#38383d").unwrap()
        } else {
            hex("#525257").unwrap()
        };
        let text_faint = if increased_contrast {
            hex("#48484f").unwrap()
        } else {
            hex("#616168").unwrap()
        };
        let accent = system_accent
            .filter(|&c| wcag_contrast_ratio(accessible_ink_on(c), c) >= 4.5)
            .unwrap_or_else(|| hex("#0066dc").unwrap());
        let focus_ring = ensure_contrast(
            system_accent.unwrap_or(accent),
            surface_raised,
            false,
            if increased_contrast { 5.6 } else { 4.6 },
        );
        let positive = hex("#16a34a").unwrap();
        let border = text.alpha(if increased_contrast { 0.28 } else { 0.11 });
        let border_subtle = text.alpha(if increased_contrast { 0.18 } else { 0.06 });
        let control_border = text.alpha(if increased_contrast { 0.62 } else { 0.50 });
        let gridline = text.alpha(if increased_contrast { 0.14 } else { 0.06 });
        let seg_track = hex("#ececef").unwrap();
        let seg_active = hex("#ffffff").unwrap();
        let seg_border = text.alpha(if increased_contrast { 0.28 } else { 0.11 });
        let seg_shadow = Some(Shadow {
            y: 1.0,
            blur: 2.0,
            color: Color::BLACK.alpha(0.07),
            ..Shadow::default()
        });
        let row_hover = text.alpha(if increased_contrast { 0.08 } else { 0.045 });
        let row_selected = text.alpha(if increased_contrast { 0.13 } else { 0.08 });

        let mut kit = Kit::from_palette_focus(
            PaletteSeed {
                bg: canvas,
                fg: text,
                accent,
            },
            PaletteFocus::Custom(focus_ring),
        );
        kit.c.bg_base = hex("#ffffff").unwrap();
        kit.c.layer_01 = surface;
        kit.c.layer_02 = surface_raised;
        kit.c.surface_raised = surface;
        kit.c.scrim = Color::BLACK.alpha(0.24);
        kit.c.text_base = text;
        kit.c.text_strong = text;
        kit.c.text_muted = text_muted;
        kit.c.text_weak = text_muted;
        kit.c.text_faint = text_faint;
        kit.c.border_base = border;
        kit.c.border_muted = border_subtle;
        kit.c.border_strong = control_border;
        kit.c.hover = row_hover;
        kit.elevation = kit.elevation.with_input([Shadow {
            spread: 1.0,
            color: control_border,
            inset: true,
            ..Shadow::default()
        }]);

        Self {
            is_dark: false,
            increased_contrast,
            kit,
            canvas,
            header_bg,
            surface,
            surface_raised,
            surface_tooltip,
            text,
            text_muted,
            text_faint,
            border,
            border_subtle,
            control_border,
            gridline,
            seg_track,
            seg_active,
            seg_border,
            seg_shadow,
            row_hover,
            row_selected,
            accent,
            focus_ring,
            positive,
            provider_palette: None,
        }
    }

    pub fn provider_color(&self, provider: UsageProviderKind) -> Color {
        if let Some(ref palette) = self.provider_palette {
            return palette[provider_palette_index(provider)];
        }
        if self.is_dark {
            match provider {
                UsageProviderKind::Claude => hex("#d97757").unwrap(),
                UsageProviderKind::Antigravity => hex("#38b2ac").unwrap(),
                UsageProviderKind::Codex => hex("#d8d8df").unwrap(),
                UsageProviderKind::OpenCode => hex("#d9a54c").unwrap(),
                UsageProviderKind::Grok => hex("#9a9aa2").unwrap(),
                UsageProviderKind::Pi => hex("#56b881").unwrap(),
                UsageProviderKind::Muse => hex("#4c8df6").unwrap(),
            }
        } else {
            match provider {
                UsageProviderKind::Claude => hex("#c25937").unwrap(),
                UsageProviderKind::Antigravity => hex("#0d7c78").unwrap(),
                UsageProviderKind::Codex => hex("#27272a").unwrap(),
                UsageProviderKind::OpenCode => hex("#9a6700").unwrap(),
                UsageProviderKind::Grok => hex("#52525b").unwrap(),
                UsageProviderKind::Pi => hex("#1f7a4c").unwrap(),
                UsageProviderKind::Muse => hex("#1a5fd6").unwrap(),
            }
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

/// Proportional UI typography for labels, names, headings, and prose (no tabular hyphen artifacts).
pub fn ui_font(size: f32, weight: f32, lh: f32) -> TextStyle {
    TextStyle::new(size, weight).lh(lh)
}

/// Tabular numeral typography strictly for numbers, currencies, percentages, dates, and axes.
pub fn num_font(size: f32, weight: f32, lh: f32) -> TextStyle {
    TextStyle::new(size, weight).lh(lh).features("'tnum' 1")
}

pub fn tnum(size: f32, weight: f32, lh: f32) -> TextStyle {
    num_font(size, weight, lh)
}

pub fn render_keycap(keys: &str, theme: &UsageTheme) -> El {
    row()
        .h(20.0)
        .px(6.0)
        .center()
        .radius(4.0)
        .fill(theme.seg_track)
        .border(1.0, theme.border)
        .child(
            text(keys)
                .font(num_font(11.0, 500.0, 14.0))
                .color(theme.text_muted),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::glass::srgb_over;

    #[test]
    fn graphite_themes_meet_wcag_aa_contrast_for_all_text_roles() {
        for (name, theme) in [
            (
                "dark",
                UsageTheme::resolve_with_system(ThemePreset::Dark, true, false, None),
            ),
            (
                "dark-ic",
                UsageTheme::resolve_with_system(ThemePreset::Dark, true, true, None),
            ),
            (
                "light",
                UsageTheme::resolve_with_system(ThemePreset::Light, false, false, None),
            ),
            (
                "light-ic",
                UsageTheme::resolve_with_system(ThemePreset::Light, false, true, None),
            ),
        ] {
            let tooltip_opaque = srgb_over(theme.surface_tooltip, theme.canvas);
            for (surf_name, surf) in [
                ("canvas", theme.canvas),
                ("surface", theme.surface),
                ("surface_raised", theme.surface_raised),
                ("seg_track", theme.seg_track),
                ("tooltip", tooltip_opaque),
            ] {
                let r_primary = wcag_contrast_ratio(theme.text, surf);
                let r_muted = wcag_contrast_ratio(theme.text_muted, surf);
                let r_faint = wcag_contrast_ratio(theme.text_faint, surf);
                assert!(
                    r_primary >= 10.0,
                    "{name}/{surf_name} primary contrast {r_primary:.2} < 10.0"
                );
                assert!(
                    r_muted >= 6.0,
                    "{name}/{surf_name} muted contrast {r_muted:.2} < 6.0"
                );
                assert!(
                    r_faint >= 4.5,
                    "{name}/{surf_name} faint contrast {r_faint:.2} < 4.5"
                );
            }

            // WCAG 1.4.11 non-text UI control boundary contrast (>= 3.0:1)
            for (surf_name, surf) in [("canvas", theme.canvas), ("surface", theme.surface)] {
                let rendered_border = srgb_over(theme.control_border, surf);
                let r_border = wcag_contrast_ratio(rendered_border, surf);
                assert!(
                    r_border >= 3.0,
                    "{name}/{surf_name} control_border contrast {r_border:.2} < 3.0"
                );
            }

            // WCAG 1.4.11 keyboard focus ring contrast (>= 4.5:1 across canvas and raised surfaces)
            for (surf_name, surf) in [
                ("canvas", theme.canvas),
                ("surface", theme.surface),
                ("surface_raised", theme.surface_raised),
            ] {
                let rendered_ring = srgb_over(theme.focus_ring, surf);
                let r_ring = wcag_contrast_ratio(rendered_ring, surf);
                assert!(
                    r_ring >= 4.5,
                    "{name}/{surf_name} focus_ring contrast {r_ring:.2} < 4.5"
                );
            }

            // Checkmark / ink on active accent (>= 4.5:1)
            let ink = accessible_ink_on(theme.accent);
            let r_check = wcag_contrast_ratio(ink, theme.accent);
            assert!(
                r_check >= 4.5,
                "{name} accent checkmark contrast {r_check:.2} < 4.5"
            );
        }
    }
}
