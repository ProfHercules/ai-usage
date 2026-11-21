use rune::{Color, El, col, el, row, text};

use crate::usage::format::format_percent;

use super::theme::{UsageTheme, tnum};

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
        .child(
            text(title)
                .font(tnum(13.5, 500.0, 18.0))
                .color(theme.text),
        );
    if let Some(aside_el) = aside {
        header = header.child(aside_el);
    }

    // Segmented horizontal bar (8px tall, 2px gaps, pill ends)
    let mut bar = row().w_full().h(8.0).gap(2.0).clip_rounded(4.0);
    for (idx, seg) in visible.iter().enumerate() {
        let share = (seg.value / total) as f32;
        let weight = (share * 1000.0).max(1.0);
        let tip = format!(
            "{} · {} · {}",
            seg.label,
            format_value(seg.value),
            format_percent(seg.value / total)
        );
        let seg_el = el()
            .key(format!("{key}-seg-{idx}"))
            .grow(weight)
            .shrink()
            .min_w(4.0)
            .h(8.0)
            .radius(2.0)
            .fill(seg.color)
            .label(tip);
        bar = bar.child(seg_el);
    }

    // Inline wrapping legend with square swatches
    let mut legend = row().w_full().flex_wrap().gap(16.0);
    for (idx, seg) in visible.iter().enumerate() {
        legend = legend.child(
            row()
                .key(format!("{key}-leg-{idx}"))
                .center_y()
                .gap(6.0)
                .child(el().size(7.0, 7.0).radius(1.5).fill(seg.color))
                .child(
                    text(seg.label)
                        .font(tnum(12.0, 400.0, 16.0))
                        .color(theme.text_muted),
                )
                .child(
                    text(format_value(seg.value))
                        .font(tnum(12.0, 500.0, 16.0))
                        .color(theme.text),
                ),
        );
    }

    Some(
        col()
            .key(key)
            .w_full()
            .gap(10.0)
            .child(header)
            .child(bar)
            .child(legend),
    )
}
