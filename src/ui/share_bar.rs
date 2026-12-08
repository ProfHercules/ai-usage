use rune::{Color, El, col, el, row, text};

use crate::usage::format::format_percent;

use super::theme::{UsageTheme, num_font, ui_font};

pub struct ShareSegment {
    pub label: &'static str,
    pub value: f64,
    pub color: Color,
}

pub fn render_share_bar(
    key: &str,
    title: &str,
    segments: &[ShareSegment],
    format_value: impl Fn(f64) -> String,
    aside: Option<El>,
    theme: &UsageTheme,
) -> Option<El> {
    let visible: Vec<&ShareSegment> = segments.iter().filter(|s| s.value > 0.0).collect();
    let total: f64 = visible.iter().map(|s| s.value).sum();
    if total <= 0.0 {
        return None;
    }

    let mut header = row()
        .w_full()
        .justify_between()
        .center_y()
        .gap(8.0)
        .child(
            text(title)
                .role("heading")
                .level(2)
                .font(ui_font(14.0, 500.0, 20.0))
                .color(theme.text),
        );
    if let Some(aside_el) = aside {
        header = header.child(aside_el);
    }

    let mut bar = row()
        .w_full()
        .h(8.0)
        .gap(1.5)
        .radius(2.5)
        .clip_rounded(2.5)
        .fill(theme.seg_track);
    for (idx, seg) in visible.iter().enumerate() {
        let share = (seg.value / total) as f32;
        let weight = (share * 1000.0).max(1.0);
        let tip = format!(
            "{} {} ({})",
            seg.label,
            format_value(seg.value),
            format_percent(seg.value / total)
        );
        let seg_el = el()
            .key(format!("{key}-seg-{idx}"))
            .grow(weight)
            .shrink()
            .min_w(3.0)
            .h(8.0)
            .fill(seg.color)
            .label(tip);
        bar = bar.child(seg_el);
    }

    let mut legend = row().w_full().flex_wrap().gaps(8.0, 20.0);
    for (idx, seg) in visible.iter().enumerate() {
        legend = legend.child(
            row()
                .key(format!("{key}-leg-{idx}"))
                .center_y()
                .gap(6.0)
                .child(el().size(8.0, 8.0).radius(2.0).fill(seg.color))
                .child(
                    text(seg.label)
                        .font(ui_font(12.0, 400.0, 16.0))
                        .color(theme.text_muted),
                )
                .child(
                    text(format_value(seg.value))
                        .font(num_font(12.0, 500.0, 16.0))
                        .color(theme.text),
                ),
        );
    }

    Some(
        col()
            .key(key)
            .w_full()
            .gap(12.0)
            .child(header)
            .child(bar)
            .child(legend),
    )
}
