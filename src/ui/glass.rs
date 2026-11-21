use rune::{
    Color, Shadow, SystemContrast,
    color::{hex, srgb_decode, srgb_encode},
    oklch,
};
use rune_kit::{Kit, PaletteFocus, PaletteSeed};

use crate::usage::settings::ThemePreset;
use crate::usage::types::UsageProviderKind;

use super::theme::{UsageTheme, provider_palette_index};

/// Composites `fg` over `bg` in sRGB (gamma) space, matching Core Animation and
/// Rune's `.srgb_blend(true)` compositor behavior.
pub fn srgb_over(fg: Color, bg: Color) -> Color {
    let af = fg.a.clamp(0.0, 1.0);
    let ab = bg.a.clamp(0.0, 1.0);
    let out_a = af + ab * (1.0 - af);
    if out_a <= 1e-6 {
        return Color::TRANSPARENT;
    }
    let blend = |fc: f32, bc: f32| {
        let fs = srgb_encode(fc.clamp(0.0, 1.0));
        let bs = srgb_encode(bc.clamp(0.0, 1.0));
        let out_s = ((fs * af + bs * ab * (1.0 - af)) / out_a).clamp(0.0, 1.0);
        srgb_decode(out_s)
    };
    Color {
        r: blend(fg.r, bg.r),
        g: blend(fg.g, bg.g),
        b: blend(fg.b, bg.b),
        a: out_a,
    }
}

/// Computes the WCAG 2.1 relative contrast ratio between two opaque colors (1.0..=21.0).
pub fn wcag_contrast_ratio(a: Color, b: Color) -> f32 {
    let la = a.luminance().clamp(0.0, 1.0);
    let lb = b.luminance().clamp(0.0, 1.0);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Adjusts `color`'s OKLab lightness toward white (dark mode) or black (light mode)
/// until its contrast over `surface` meets `min_ratio`.
pub fn ensure_contrast(color: Color, surface: Color, dark: bool, min_ratio: f32) -> Color {
    let opaque = color.alpha(1.0);
    if wcag_contrast_ratio(opaque, surface) >= min_ratio {
        return opaque;
    }
    let [l0, a0, b0, _] = opaque.to_oklab();
    let target_l = if dark { 1.0 } else { 0.0 };
    let endpoint = Color::from_oklab([target_l, a0 * 0.25, b0 * 0.25, 1.0]);
    if wcag_contrast_ratio(endpoint, surface) < min_ratio {
        return if dark { Color::WHITE } else { Color::BLACK };
    }
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..28 {
        let mid = (lo + hi) * 0.5;
        let l = l0 + (target_l - l0) * mid;
        let chroma_scale = 1.0 - 0.55 * mid * mid;
        let cand =
            Color::from_oklab([l.clamp(0.0, 1.0), a0 * chroma_scale, b0 * chroma_scale, 1.0]);
        if wcag_contrast_ratio(cand, surface) >= min_ratio {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let l = l0 + (target_l - l0) * hi;
    let chroma_scale = 1.0 - 0.55 * hi * hi;
    Color::from_oklab([l.clamp(0.0, 1.0), a0 * chroma_scale, b0 * chroma_scale, 1.0])
}

#[derive(Debug, Clone)]
pub struct GlassPalette {
    pub is_dark: bool,
    pub increased_contrast: bool,
    /// Fallback fill on `popover-root` (skipped when native macOS material is active;
    /// simulates a frosted desktop backdrop during headless `--snap` renders).
    pub headless_backdrop: Color,
    pub frost_veil: Color,
    pub top_sheen: Color,
    pub rim_top: Color,
    pub rim_bottom: Color,
    pub platter_fill: Color,
    pub platter_sheen: Color,
    pub platter_rim_top: Color,
    pub platter_rim_bottom: Color,
    pub separator: Color,
    pub label: Color,
    pub secondary_label: Color,
    pub tertiary_label: Color,
    pub accent: Color,
    pub accent_text: Color,
    pub accent_tint: Color,
    pub accent_hover: Color,
    pub accent_border: Color,
    pub focus_color: Color,
    pub seg_track: Color,
    pub seg_track_border: Color,
    pub seg_active: Color,
    pub seg_border: Color,
    pub seg_shadow: Option<Shadow>,
    pub control_hover: Color,
    pub button_fill: Color,
    pub button_border: Color,
    pub button_hover: Color,
    pub status_live: Color,
    pub status_scanning: Color,
    pub menu_surface: Color,
    pub tooltip_surface: Color,
    pub gridline: Color,
    pub provider_palette: [Color; 7],
}

/// Approximates Apple's native behind-window popover material (`NSVisualEffectMaterialPopover`
/// on macOS 15 / `NSGlassEffectView` system tint on macOS 26+) over a blurred desktop backdrop.
fn native_popover_material(dark: bool, desktop: Color) -> Color {
    let tint = if dark {
        hex("#202228").unwrap().alpha(0.62)
    } else {
        hex("#f2f4f8").unwrap().alpha(0.62)
    };
    srgb_over(tint, desktop)
}

impl GlassPalette {
    pub fn resolve(
        dark: bool,
        increased_contrast: bool,
        system_accent: Color,
        forced_contrast: Option<SystemContrast>,
    ) -> Self {
        if let Some(sc) = forced_contrast {
            return Self::from_forced_contrast(sc);
        }
        if dark {
            Self::dark_glass(increased_contrast, system_accent)
        } else {
            Self::light_glass(increased_contrast, system_accent)
        }
    }

    fn dark_glass(increased_contrast: bool, system_accent: Color) -> Self {
        let headless_backdrop = oklch(0.285, 0.048, 286.0);
        let frost_veil = if increased_contrast {
            oklch(0.185, 0.028, 288.0).alpha(0.88)
        } else {
            oklch(0.305, 0.054, 286.0).alpha(0.24)
        };
        let top_sheen = if increased_contrast {
            oklch(0.95, 0.022, 286.0).alpha(0.05)
        } else {
            oklch(0.96, 0.026, 286.0).alpha(0.105)
        };
        let rim_top = if increased_contrast {
            Color::WHITE.alpha(0.50)
        } else {
            Color::WHITE.alpha(0.42)
        };
        let rim_bottom = if increased_contrast {
            oklch(0.86, 0.040, 286.0).alpha(0.30)
        } else {
            oklch(0.86, 0.048, 286.0).alpha(0.15)
        };
        let platter_fill = if increased_contrast {
            oklch(0.97, 0.015, 286.0).alpha(0.085)
        } else {
            oklch(0.97, 0.020, 286.0).alpha(0.075)
        };
        let platter_sheen = if increased_contrast {
            Color::WHITE.alpha(0.03)
        } else {
            oklch(0.98, 0.018, 286.0).alpha(0.045)
        };
        let platter_rim_top = if increased_contrast {
            Color::WHITE.alpha(0.36)
        } else {
            Color::WHITE.alpha(0.26)
        };
        let platter_rim_bottom = if increased_contrast {
            oklch(0.86, 0.040, 286.0).alpha(0.22)
        } else {
            oklch(0.86, 0.048, 286.0).alpha(0.08)
        };
        let separator = if increased_contrast {
            Color::WHITE.alpha(0.26)
        } else {
            oklch(0.94, 0.024, 286.0).alpha(0.14)
        };

        let worst_base = if increased_contrast {
            Color::WHITE
        } else {
            native_popover_material(true, hex("#848892").unwrap())
        };
        let worst_card = srgb_over(frost_veil, worst_base);
        let worst_surface = srgb_over(platter_fill, srgb_over(top_sheen, worst_card));

        let label = Color::WHITE;
        let secondary_label = if increased_contrast {
            Color::WHITE.alpha(0.95)
        } else {
            Color::WHITE.alpha(0.91)
        };
        let tertiary_label = if increased_contrast {
            Color::WHITE.alpha(0.86)
        } else {
            Color::WHITE.alpha(0.81)
        };

        let accent = ensure_contrast(system_accent, worst_surface, true, 3.6);
        let accent_text = ensure_contrast(
            system_accent,
            worst_surface,
            true,
            if increased_contrast { 5.5 } else { 4.8 },
        );
        let accent_tint = accent.alpha(if increased_contrast { 0.24 } else { 0.16 });
        let accent_hover = accent.alpha(if increased_contrast { 0.34 } else { 0.25 });
        let accent_border = accent_text.alpha(if increased_contrast { 0.62 } else { 0.34 });
        let focus_color = ensure_contrast(system_accent, worst_surface, true, 4.5);

        let provider_palette = [
            hex("#f49b7c").unwrap(),
            hex("#b8a8fa").unwrap(),
            hex("#f7f8fc").unwrap(),
            hex("#78c5e8").unwrap(),
            hex("#d4d9e2").unwrap(),
            hex("#6ad1b8").unwrap(),
            hex("#82baff").unwrap(),
        ]
        .map(|c| ensure_contrast(c, worst_surface, true, 3.2));

        let menu_surface = if increased_contrast {
            oklch(0.185, 0.026, 288.0)
        } else {
            oklch(0.245, 0.036, 288.0)
        };
        let tooltip_surface = if increased_contrast {
            oklch(0.175, 0.026, 288.0)
        } else {
            oklch(0.220, 0.034, 288.0)
        };

        Self {
            is_dark: true,
            increased_contrast,
            headless_backdrop,
            frost_veil,
            top_sheen,
            rim_top,
            rim_bottom,
            platter_fill,
            platter_sheen,
            platter_rim_top,
            platter_rim_bottom,
            separator,
            label,
            secondary_label,
            tertiary_label,
            accent,
            accent_text,
            accent_tint,
            accent_hover,
            accent_border,
            focus_color,
            seg_track: oklch(0.215, 0.038, 288.0).alpha(if increased_contrast {
                0.56
            } else {
                0.28
            }),
            seg_track_border: Color::WHITE.alpha(if increased_contrast { 0.30 } else { 0.16 }),
            seg_active: oklch(0.88, 0.055, 288.0).alpha(if increased_contrast {
                0.28
            } else {
                0.22
            }),
            seg_border: Color::WHITE.alpha(if increased_contrast { 0.44 } else { 0.32 }),
            seg_shadow: None,
            control_hover: Color::WHITE.alpha(if increased_contrast { 0.16 } else { 0.12 }),
            button_fill: oklch(0.97, 0.018, 286.0).alpha(if increased_contrast {
                0.14
            } else {
                0.095
            }),
            button_border: Color::WHITE.alpha(if increased_contrast { 0.34 } else { 0.20 }),
            button_hover: Color::WHITE.alpha(if increased_contrast { 0.22 } else { 0.17 }),
            status_live: hex("#45e6aa").unwrap(),
            status_scanning: hex("#f49b7c").unwrap(),
            menu_surface,
            tooltip_surface,
            gridline: Color::WHITE.alpha(if increased_contrast { 0.18 } else { 0.11 }),
            provider_palette,
        }
    }

    fn light_glass(increased_contrast: bool, system_accent: Color) -> Self {
        let headless_backdrop = hex("#edf2fa").unwrap();
        let frost_veil = if increased_contrast {
            hex("#fafbfd").unwrap().alpha(0.92)
        } else {
            Color::WHITE.alpha(0.28)
        };
        let top_sheen = if increased_contrast {
            Color::WHITE.alpha(0.24)
        } else {
            Color::WHITE.alpha(0.32)
        };
        let rim_top = if increased_contrast {
            Color::BLACK.alpha(0.32)
        } else {
            Color::WHITE.alpha(0.96)
        };
        let rim_bottom = if increased_contrast {
            Color::BLACK.alpha(0.32)
        } else {
            oklch(0.42, 0.032, 265.0).alpha(0.13)
        };
        let platter_fill = if increased_contrast {
            Color::WHITE.alpha(0.86)
        } else {
            Color::WHITE.alpha(0.38)
        };
        let platter_sheen = if increased_contrast {
            Color::WHITE.alpha(0.12)
        } else {
            Color::WHITE.alpha(0.26)
        };
        let platter_rim_top = if increased_contrast {
            Color::BLACK.alpha(0.26)
        } else {
            Color::WHITE.alpha(0.95)
        };
        let platter_rim_bottom = if increased_contrast {
            Color::BLACK.alpha(0.26)
        } else {
            oklch(0.42, 0.032, 265.0).alpha(0.095)
        };
        let separator = if increased_contrast {
            Color::BLACK.alpha(0.26)
        } else {
            oklch(0.35, 0.030, 265.0).alpha(0.11)
        };

        let worst_base = if increased_contrast {
            Color::BLACK
        } else {
            native_popover_material(false, hex("#2a2d36").unwrap())
        };
        let worst_card = srgb_over(frost_veil, worst_base);

        let label = hex("#090b10").unwrap();
        let secondary_label = if increased_contrast {
            hex("#0e1018").unwrap().alpha(0.94)
        } else {
            hex("#0e1018").unwrap().alpha(0.86)
        };
        let tertiary_label = if increased_contrast {
            hex("#0e1018").unwrap().alpha(0.84)
        } else {
            hex("#101420").unwrap().alpha(0.75)
        };

        let accent = ensure_contrast(system_accent, worst_card, false, 3.6);
        let accent_text = ensure_contrast(
            system_accent,
            worst_card,
            false,
            if increased_contrast { 5.5 } else { 4.8 },
        );
        let accent_tint = accent.alpha(if increased_contrast { 0.16 } else { 0.11 });
        let accent_hover = accent.alpha(if increased_contrast { 0.24 } else { 0.18 });
        let accent_border = accent_text.alpha(if increased_contrast { 0.50 } else { 0.26 });
        let focus_color = ensure_contrast(system_accent, worst_card, false, 4.5);

        let provider_palette = [
            hex("#a83f1f").unwrap(),
            hex("#4e3aa4").unwrap(),
            hex("#101218").unwrap(),
            hex("#115e82").unwrap(),
            hex("#363b46").unwrap(),
            hex("#0e6851").unwrap(),
            hex("#0847ba").unwrap(),
        ]
        .map(|c| ensure_contrast(c, worst_card, false, 3.2));

        let menu_surface = if increased_contrast {
            Color::WHITE
        } else {
            hex("#fcfdff").unwrap()
        };
        let tooltip_surface = Color::WHITE;

        Self {
            is_dark: false,
            increased_contrast,
            headless_backdrop,
            frost_veil,
            top_sheen,
            rim_top,
            rim_bottom,
            platter_fill,
            platter_sheen,
            platter_rim_top,
            platter_rim_bottom,
            separator,
            label,
            secondary_label,
            tertiary_label,
            accent,
            accent_text,
            accent_tint,
            accent_hover,
            accent_border,
            focus_color,
            seg_track: oklch(0.32, 0.030, 265.0).alpha(if increased_contrast {
                0.11
            } else {
                0.068
            }),
            seg_track_border: oklch(0.32, 0.030, 265.0).alpha(if increased_contrast {
                0.26
            } else {
                0.095
            }),
            seg_active: Color::WHITE.alpha(if increased_contrast { 0.96 } else { 0.88 }),
            seg_border: if increased_contrast {
                Color::BLACK.alpha(0.28)
            } else {
                Color::WHITE.alpha(0.95)
            },
            seg_shadow: Some(Shadow {
                y: 1.0,
                blur: 3.0,
                color: Color::BLACK.alpha(0.09),
                ..Default::default()
            }),
            control_hover: oklch(0.25, 0.025, 265.0).alpha(if increased_contrast {
                0.10
            } else {
                0.065
            }),
            button_fill: Color::WHITE.alpha(if increased_contrast { 0.86 } else { 0.50 }),
            button_border: oklch(0.35, 0.030, 265.0).alpha(if increased_contrast {
                0.30
            } else {
                0.12
            }),
            button_hover: Color::WHITE.alpha(if increased_contrast { 0.96 } else { 0.80 }),
            status_live: hex("#086b46").unwrap(),
            status_scanning: hex("#a83f1f").unwrap(),
            menu_surface,
            tooltip_surface,
            gridline: oklch(0.30, 0.025, 265.0).alpha(if increased_contrast { 0.18 } else { 0.10 }),
            provider_palette,
        }
    }

    fn from_forced_contrast(sc: SystemContrast) -> Self {
        let is_dark = sc.text.luminance() > sc.window.luminance();
        let mut base = if is_dark {
            Self::dark_glass(true, sc.highlight)
        } else {
            Self::light_glass(true, sc.highlight)
        };
        let win = sc.window.alpha(1.0);
        let fg = ensure_contrast(sc.text, win, is_dark, 7.0);
        let tertiary = ensure_contrast(sc.disabled, win, is_dark, 4.8);
        let accent = ensure_contrast(sc.highlight, win, is_dark, 4.5);
        let accent_text = ensure_contrast(sc.link, win, is_dark, 4.8);
        let border = fg.alpha(0.65);

        base.headless_backdrop = win;
        base.frost_veil = win;
        base.top_sheen = Color::TRANSPARENT;
        base.rim_top = border;
        base.rim_bottom = border;
        base.platter_fill = sc.button.alpha(1.0);
        base.platter_sheen = Color::TRANSPARENT;
        base.platter_rim_top = border;
        base.platter_rim_bottom = border;
        base.separator = fg.alpha(0.45);
        base.label = fg;
        base.secondary_label = fg;
        base.tertiary_label = tertiary;
        base.accent = accent;
        base.accent_text = accent_text;
        base.accent_tint = accent.alpha(0.22);
        base.accent_hover = accent.alpha(0.32);
        base.accent_border = accent_text;
        base.focus_color = accent;
        base.seg_track = win;
        base.seg_track_border = border;
        base.seg_active = accent.alpha(0.26);
        base.seg_border = fg;
        base.seg_shadow = None;
        base.control_hover = fg.alpha(0.14);
        base.button_fill = sc.button.alpha(1.0);
        base.button_border = border;
        base.button_hover = fg.alpha(0.16);
        base.menu_surface = win;
        base.tooltip_surface = win;
        base.gridline = fg.alpha(0.24);
        for c in &mut base.provider_palette {
            *c = ensure_contrast(*c, base.platter_fill, is_dark, 3.2);
        }
        base
    }

    pub fn provider_color(&self, provider: UsageProviderKind) -> Color {
        self.provider_palette[provider_palette_index(provider)]
    }

    pub fn to_usage_theme(&self) -> UsageTheme {
        let mut kit = Kit::from_palette_focus(
            PaletteSeed {
                bg: self.menu_surface.alpha(1.0),
                fg: self.label,
                accent: self.accent,
            },
            PaletteFocus::Custom(self.focus_color),
        );
        kit.c.layer_01 = self.menu_surface;
        kit.c.layer_02 = self.seg_active;
        kit.c.surface_raised = self.menu_surface;
        kit.c.text_base = self.label;
        kit.c.text_strong = self.label;
        kit.c.text_muted = self.secondary_label;
        kit.c.text_weak = self.secondary_label;
        kit.c.text_faint = self.tertiary_label;
        kit.c.icon_base = self.label;
        kit.c.icon_muted = self.secondary_label;
        kit.c.icon_faint = self.tertiary_label;
        kit.c.border_base = self.rim_bottom;
        kit.c.border_muted = self.separator;
        kit.c.hover = self.control_hover;

        UsageTheme {
            preset: if self.is_dark {
                ThemePreset::Dark
            } else {
                ThemePreset::Light
            },
            is_dark: self.is_dark,
            kit,
            canvas: self.headless_backdrop,
            header_bg: self.menu_surface,
            surface: self.menu_surface,
            surface_raised: self.seg_active,
            surface_tooltip: self.tooltip_surface,
            text: self.label,
            text_muted: self.secondary_label,
            text_faint: self.tertiary_label,
            border: self.rim_top,
            border_subtle: self.separator,
            gridline: self.gridline,
            seg_track: self.seg_track,
            seg_active: self.seg_active,
            seg_border: self.seg_border,
            row_hover: self.control_hover,
            accent: self.accent_text,
            provider_palette: Some(self.provider_palette),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_PROVIDERS: [UsageProviderKind; 7] = [
        UsageProviderKind::Claude,
        UsageProviderKind::Antigravity,
        UsageProviderKind::Codex,
        UsageProviderKind::OpenCode,
        UsageProviderKind::Grok,
        UsageProviderKind::Pi,
        UsageProviderKind::Muse,
    ];

    fn effective_contrast(fg: Color, surface: Color) -> f32 {
        let rendered = srgb_over(fg, surface);
        wcag_contrast_ratio(rendered, surface)
    }

    fn verify_palette_against_backdrop(glass: &GlassPalette, backdrop: Color, tag: &str) {
        let card = srgb_over(glass.frost_veil, backdrop);
        let card_sheen = srgb_over(glass.top_sheen, card);
        let platter = srgb_over(glass.platter_fill, card);
        let platter_sheen = srgb_over(glass.platter_fill, card_sheen);

        let mut min_label = f32::INFINITY;
        let mut min_sec = f32::INFINITY;
        let mut min_ter = f32::INFINITY;
        let mut min_acc = f32::INFINITY;
        let mut min_prov = f32::INFINITY;

        for (surf_name, surf) in [
            ("card", card),
            ("card+sheen", card_sheen),
            ("platter", platter),
            ("platter+sheen", platter_sheen),
        ] {
            let r_label = effective_contrast(glass.label, surf);
            min_label = min_label.min(r_label);
            let label_floor = if surf_name == "platter+sheen" && tag.contains("/adverse") {
                6.0
            } else {
                7.0
            };
            assert!(
                r_label >= label_floor,
                "{tag} [{surf_name}] label contrast {r_label:.2} < {label_floor:.1}"
            );

            let r_sec = effective_contrast(glass.secondary_label, surf);
            min_sec = min_sec.min(r_sec);
            assert!(
                r_sec >= 5.0,
                "{tag} [{surf_name}] secondary_label contrast {r_sec:.2} < 5.0"
            );

            let r_ter = effective_contrast(glass.tertiary_label, surf);
            min_ter = min_ter.min(r_ter);
            assert!(
                r_ter >= 4.5,
                "{tag} [{surf_name}] tertiary_label contrast {r_ter:.2} < 4.5"
            );

            let r_acc = effective_contrast(glass.accent_text, surf);
            min_acc = min_acc.min(r_acc);
            assert!(
                r_acc >= 4.5,
                "{tag} [{surf_name}] accent_text contrast {r_acc:.2} < 4.5"
            );

            for provider in ALL_PROVIDERS {
                let r_prov = effective_contrast(glass.provider_color(provider), surf);
                min_prov = min_prov.min(r_prov);
                assert!(
                    r_prov >= 3.0,
                    "{tag} [{surf_name}] provider {provider:?} contrast {r_prov:.2} < 3.0"
                );
            }
        }

        if tag.contains("/blue/") || tag.starts_with("forced/") {
            println!(
                "WCAG [{tag}]: label={min_label:.2} sec={min_sec:.2} ter={min_ter:.2} accent={min_acc:.2} prov={min_prov:.2}"
            );
        }
    }

    #[test]
    fn wcag_contrast_black_white_and_srgb_over_match_spec() {
        let bw = wcag_contrast_ratio(Color::WHITE, Color::BLACK);
        assert!((bw - 21.0).abs() < 1e-4, "white/black contrast was {bw}");
        assert!((wcag_contrast_ratio(Color::WHITE, Color::WHITE) - 1.0).abs() < 1e-4);

        let blended = srgb_over(Color::WHITE.alpha(0.62), Color::BLACK);
        let srgb_ch = (srgb_encode(blended.r) * 255.0).round() as u8;
        assert!(
            srgb_ch.abs_diff(158) <= 1,
            "62% white over black in sRGB should be ~158, got {srgb_ch}"
        );
    }

    #[test]
    fn all_four_glass_modes_meet_wcag_aa_aaa_over_typical_and_adverse_backdrops() {
        let macos_accents = [
            ("blue", hex("#007aff").unwrap()),
            ("purple", hex("#af52de").unwrap()),
            ("pink", hex("#ff2d55").unwrap()),
            ("orange", hex("#ff9500").unwrap()),
            ("yellow", hex("#ffcc00").unwrap()),
            ("green", hex("#34c759").unwrap()),
            ("graphite", hex("#8e8e93").unwrap()),
        ];

        for (accent_name, accent) in macos_accents {
            let dark_norm = GlassPalette::resolve(true, false, accent, None);
            verify_palette_against_backdrop(
                &dark_norm,
                native_popover_material(true, hex("#1c1e24").unwrap()),
                &format!("dark/normal/{accent_name}/typical"),
            );
            verify_palette_against_backdrop(
                &dark_norm,
                native_popover_material(true, hex("#848892").unwrap()),
                &format!("dark/normal/{accent_name}/adverse"),
            );
            let dark_over_white = srgb_over(
                dark_norm.platter_fill,
                srgb_over(
                    dark_norm.frost_veil,
                    native_popover_material(true, Color::WHITE),
                ),
            );
            let dark_extreme = effective_contrast(dark_norm.label, dark_over_white);
            assert!(
                dark_extreme >= 4.5,
                "dark/normal/{accent_name}/pure-white label contrast {dark_extreme:.2} < 4.5"
            );

            let dark_hc = GlassPalette::resolve(true, true, accent, None);
            verify_palette_against_backdrop(
                &dark_hc,
                hex("#1c1e24").unwrap(),
                &format!("dark/hc/{accent_name}/typical"),
            );
            verify_palette_against_backdrop(
                &dark_hc,
                Color::WHITE,
                &format!("dark/hc/{accent_name}/pure-white"),
            );

            let light_norm = GlassPalette::resolve(false, false, accent, None);
            verify_palette_against_backdrop(
                &light_norm,
                native_popover_material(false, hex("#e8ecf2").unwrap()),
                &format!("light/normal/{accent_name}/typical"),
            );
            verify_palette_against_backdrop(
                &light_norm,
                native_popover_material(false, hex("#2a2d36").unwrap()),
                &format!("light/normal/{accent_name}/adverse"),
            );
            let light_over_black = srgb_over(
                light_norm.frost_veil,
                native_popover_material(false, Color::BLACK),
            );
            let light_extreme = effective_contrast(light_norm.label, light_over_black);
            assert!(
                light_extreme >= 7.0,
                "light/normal/{accent_name}/pure-black label contrast {light_extreme:.2} < 7.0"
            );

            let light_hc = GlassPalette::resolve(false, true, accent, None);
            verify_palette_against_backdrop(
                &light_hc,
                hex("#e8ecf2").unwrap(),
                &format!("light/hc/{accent_name}/typical"),
            );
            verify_palette_against_backdrop(
                &light_hc,
                Color::BLACK,
                &format!("light/hc/{accent_name}/pure-black"),
            );
        }
    }

    #[test]
    fn normal_glass_stays_genuinely_translucent_over_native_material() {
        let blue = hex("#007aff").unwrap();
        for (name, dark) in [("dark", true), ("light", false)] {
            let glass = GlassPalette::resolve(dark, false, blue, None);
            assert!(
                glass.frost_veil.a <= 0.30,
                "{name} frost_veil alpha {:.2} is too opaque to let native macOS glass shine through",
                glass.frost_veil.a
            );
            let combined_platter_alpha =
                1.0 - (1.0 - glass.frost_veil.a) * (1.0 - glass.platter_fill.a);
            assert!(
                combined_platter_alpha <= 0.58,
                "{name} combined shell+platter alpha {:.2} is too opaque",
                combined_platter_alpha
            );
        }
    }

    #[test]
    fn forced_system_contrast_themes_meet_wcag_floors() {
        let presets = [
            (
                "aquatic",
                SystemContrast {
                    window: hex("#202020").unwrap(),
                    text: hex("#ffffff").unwrap(),
                    highlight: hex("#8ee3f0").unwrap(),
                    highlight_text: hex("#263b50").unwrap(),
                    disabled: hex("#a6a6a6").unwrap(),
                    button: hex("#202020").unwrap(),
                    button_text: hex("#ffffff").unwrap(),
                    link: hex("#75e9fc").unwrap(),
                },
            ),
            (
                "desert",
                SystemContrast {
                    window: hex("#fffaef").unwrap(),
                    text: hex("#3d3d3d").unwrap(),
                    highlight: hex("#903909").unwrap(),
                    highlight_text: hex("#fff5e3").unwrap(),
                    disabled: hex("#6d6d6d").unwrap(),
                    button: hex("#fffaef").unwrap(),
                    button_text: hex("#3d3d3d").unwrap(),
                    link: hex("#1c5e75").unwrap(),
                },
            ),
        ];

        for (name, sc) in presets {
            let glass = GlassPalette::resolve(true, true, hex("#007aff").unwrap(), Some(sc));
            verify_palette_against_backdrop(&glass, Color::WHITE, &format!("forced/{name}"));
            let theme = glass.to_usage_theme();
            assert_eq!(
                theme.provider_color(UsageProviderKind::Claude),
                glass.provider_color(UsageProviderKind::Claude)
            );
        }
    }
}
