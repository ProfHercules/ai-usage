use std::collections::HashMap;

use rune::{El, Image, LineCap, Path, PointerEvent, Shape, Tx, canvas, col, el, row, text};

use crate::usage::format::{
    format_day_axis_with_year, format_day_short_with_year, format_hour_axis, format_hour_short,
    format_month_axis, format_month_short, format_tokens_f64, format_usd, format_week_short,
};
use crate::usage::types::{
    ChartMode, ChartResolution, DailyTotals, HourlyTotals, UsageMetric, UsageProviderKind,
    UsageWindow,
};

pub fn apply_chart_mode(values: &[f64], mode: ChartMode) -> Vec<f64> {
    match mode {
        ChartMode::Periodic => values.to_vec(),
        ChartMode::Cumulative => {
            let mut acc = 0.0f64;
            values
                .iter()
                .map(|&v| {
                    crate::usage::types::saturating_add_f64(&mut acc, v);
                    acc
                })
                .collect()
        }
    }
}

use super::icons::provider_icon_el;
use super::theme::{UsageTheme, tnum};

const VIEW_WIDTH: f32 = 960.0;
const VIEW_HEIGHT: f32 = 224.0;
const PLOT_TOP: f32 = 8.0;
const TICK_COUNT: usize = 3;

#[derive(Debug, Clone, Copy, Default)]
pub struct ChartHover {
    pub index: usize,
    pub local_x: f32,
    pub local_y: f32,
}

#[derive(Clone, Copy)]
struct Point {
    x: f32,
    y: f32,
}

struct CurveSegment {
    from: Point,
    c1: Point,
    c2: Point,
    to: Point,
}

fn monotone_tangents(points: &[Point]) -> Vec<f32> {
    let n = points.len();
    if n < 2 {
        return vec![0.0; n];
    }
    let mut slopes = Vec::with_capacity(n - 1);
    for i in 0..n - 1 {
        let dx = points[i + 1].x - points[i].x;
        let dy = points[i + 1].y - points[i].y;
        slopes.push(if dx == 0.0 { 0.0 } else { dy / dx });
    }

    let mut tangents = vec![0.0f32; n];
    tangents[0] = slopes[0];
    tangents[n - 1] = slopes[n - 2];
    for i in 1..n - 1 {
        let prev = slopes[i - 1];
        let next = slopes[i];
        tangents[i] = if prev * next <= 0.0 {
            0.0
        } else {
            (prev + next) * 0.5
        };
    }

    for i in 0..n - 1 {
        let slope = slopes[i];
        if slope == 0.0 {
            tangents[i] = 0.0;
            tangents[i + 1] = 0.0;
            continue;
        }
        let a = tangents[i] / slope;
        let b = tangents[i + 1] / slope;
        let mag = a * a + b * b;
        if mag > 9.0 {
            let scale = 3.0 / mag.sqrt();
            tangents[i] = scale * a * slope;
            tangents[i + 1] = scale * b * slope;
        }
    }
    tangents
}

fn smooth_curve(points: &[Point]) -> Vec<CurveSegment> {
    if points.len() < 2 {
        return Vec::new();
    }
    let tangents = monotone_tangents(points);
    let mut segs = Vec::with_capacity(points.len() - 1);
    for i in 0..points.len() - 1 {
        let from = points[i];
        let to = points[i + 1];
        let dx = to.x - from.x;
        segs.push(CurveSegment {
            from,
            c1: Point {
                x: from.x + dx / 3.0,
                y: from.y + tangents[i] * dx / 3.0,
            },
            c2: Point {
                x: to.x - dx / 3.0,
                y: to.y - tangents[i + 1] * dx / 3.0,
            },
            to,
        });
    }
    segs
}

fn nice_scale(peak: f64, count: usize) -> (f64, Vec<f64>) {
    if peak <= 0.0 || !peak.is_finite() {
        return (0.0, vec![0.0]);
    }
    let raw_step = peak / count.max(1) as f64;
    let magnitude = 10f64.powf(raw_step.log10().floor());
    let normalized = raw_step / magnitude;
    let factor = if normalized > 5.0 {
        10.0
    } else if normalized > 2.0 {
        5.0
    } else if normalized > 1.0 {
        2.0
    } else {
        1.0
    };
    let step = factor * magnitude;
    if !step.is_finite() || step <= 0.0 {
        return (peak, vec![0.0, peak]);
    }
    let max = (peak / step).ceil() * step;
    if !max.is_finite() || max <= 0.0 {
        return (peak, vec![0.0, peak]);
    }
    let tick_count = ((max / step).round() as usize).clamp(1, 32);
    let mut ticks = Vec::with_capacity(tick_count + 1);
    for i in 0..=tick_count {
        let v = (i as f64) * step;
        if !v.is_finite() {
            break;
        }
        ticks.push(v);
    }
    (max, ticks)
}

fn value_to_y(value: f64, max: f64) -> f32 {
    if max <= 0.0 {
        VIEW_HEIGHT
    } else {
        let frac = (value / max).clamp(0.0, 1.0) as f32;
        VIEW_HEIGHT - frac * (VIEW_HEIGHT - PLOT_TOP)
    }
}

pub enum ChartPeriods<'a> {
    Days {
        days: &'a [String],
        daily: &'a [DailyTotals],
        include_year: bool,
    },
    Weeks {
        weeks: &'a [String],
        weekly: &'a [DailyTotals],
        include_year: bool,
    },
    Months {
        months: &'a [String],
        monthly: &'a [DailyTotals],
    },
    Hours {
        hours: &'a [i64],
        hourly: &'a [HourlyTotals],
    },
}

impl<'a> ChartPeriods<'a> {
    pub fn from_window(
        window: &UsageWindow,
        periods: &'a [String],
        hours: &'a [i64],
        daily: &'a [DailyTotals],
        hourly: &'a [HourlyTotals],
    ) -> Self {
        let include_year = window.since_day.get(..4) != window.until_day.get(..4);
        match window.resolution {
            ChartResolution::Hour => Self::Hours { hours, hourly },
            ChartResolution::Day => Self::Days {
                days: periods,
                daily,
                include_year,
            },
            ChartResolution::Week => Self::Weeks {
                weeks: periods,
                weekly: daily,
                include_year,
            },
            ChartResolution::Month => Self::Months {
                months: periods,
                monthly: daily,
            },
        }
    }
}

fn collect_period_values(
    keys: &[String],
    entries: &[DailyTotals],
    providers: &[UsageProviderKind],
    metric: UsageMetric,
) -> HashMap<UsageProviderKind, Vec<f64>> {
    let by_key: HashMap<&str, &DailyTotals> = entries.iter().map(|d| (d.day.as_str(), d)).collect();
    let mut map: HashMap<UsageProviderKind, Vec<f64>> = HashMap::new();
    for &p in providers {
        let vals: Vec<f64> = keys
            .iter()
            .map(|k| {
                by_key
                    .get(k.as_str())
                    .and_then(|d| d.by_provider.get(&p))
                    .map_or(0.0, |v| match metric {
                        UsageMetric::Tokens => v.total_tokens as f64,
                        UsageMetric::Cost => v.cost_usd,
                    })
            })
            .collect();
        map.insert(p, vals);
    }
    map
}

pub struct ChartProps<'a> {
    pub key: &'a str,
    pub providers: &'a [UsageProviderKind],
    pub periods: ChartPeriods<'a>,
    pub metric: UsageMetric,
    pub mode: ChartMode,
    pub plot_width_hint: f32,
    pub plot_height: f32,
    pub hover: Option<ChartHover>,
    pub antigravity_img: Option<&'a Image>,
    pub compact: bool,
}

pub fn render_provider_chart<S: 'static>(
    props: ChartProps<'_>,
    theme: &UsageTheme,
    on_move: impl Fn(&mut S, usize, f32, f32, &mut Tx) + 'static,
    on_leave: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let (period_count, axis_labels, tooltip_labels, mut provider_values): (
        usize,
        Vec<String>,
        Vec<String>,
        HashMap<UsageProviderKind, Vec<f64>>,
    ) = match props.periods {
        ChartPeriods::Days {
            days,
            daily,
            include_year,
        } => {
            let map = collect_period_values(days, daily, props.providers, props.metric);
            let axis: Vec<String> = days
                .iter()
                .map(|d| format_day_axis_with_year(d, include_year))
                .collect();
            let tips: Vec<String> = days
                .iter()
                .map(|d| format_day_short_with_year(d, include_year))
                .collect();
            (days.len(), axis, tips, map)
        }
        ChartPeriods::Weeks {
            weeks,
            weekly,
            include_year,
        } => {
            let map = collect_period_values(weeks, weekly, props.providers, props.metric);
            let axis: Vec<String> = weeks
                .iter()
                .map(|w| format_day_axis_with_year(w, include_year))
                .collect();
            let tips: Vec<String> = weeks
                .iter()
                .map(|w| format!("Week of {}", format_week_short(w, include_year)))
                .collect();
            (weeks.len(), axis, tips, map)
        }
        ChartPeriods::Months { months, monthly } => {
            let map = collect_period_values(months, monthly, props.providers, props.metric);
            let axis: Vec<String> = months.iter().map(|m| format_month_axis(m)).collect();
            let tips: Vec<String> = months.iter().map(|m| format_month_short(m)).collect();
            (months.len(), axis, tips, map)
        }
        ChartPeriods::Hours { hours, hourly } => {
            let by_hour: HashMap<i64, &HourlyTotals> =
                hourly.iter().map(|h| (h.hour_start_ms, h)).collect();
            let mut map: HashMap<UsageProviderKind, Vec<f64>> = HashMap::new();
            for &p in props.providers {
                let vals: Vec<f64> = hours
                    .iter()
                    .map(|&h| {
                        by_hour
                            .get(&h)
                            .and_then(|entry| entry.by_provider.get(&p))
                            .map_or(0.0, |v| match props.metric {
                                UsageMetric::Tokens => v.total_tokens as f64,
                                UsageMetric::Cost => v.cost_usd,
                            })
                    })
                    .collect();
                map.insert(p, vals);
            }
            let axis: Vec<String> = hours.iter().map(|&h| format_hour_axis(h)).collect();
            let tips: Vec<String> = hours.iter().map(|&h| format_hour_short(h)).collect();
            (hours.len(), axis, tips, map)
        }
    };

    for vals in provider_values.values_mut() {
        *vals = apply_chart_mode(vals, props.mode);
    }

    let peak = provider_values
        .values()
        .flat_map(|v| v.iter().copied())
        .fold(0.0f64, f64::max);
    let tick_target = if props.compact { 2 } else { TICK_COUNT };
    let (scale_max, ticks) = nice_scale(peak, tick_target);
    let stroke_w = if props.compact { 1.75 } else { 1.85 };

    let step_x = if period_count < 2 {
        0.0
    } else {
        VIEW_WIDTH / (period_count - 1) as f32
    };

    // Sort providers by descending total so largest area draws first and smaller series stay crisp on top
    let mut series: Vec<(UsageProviderKind, f64, &[f64])> = props
        .providers
        .iter()
        .filter_map(|&p| {
            let vals = provider_values.get(&p)?;
            let total: f64 = match props.mode {
                ChartMode::Periodic => vals.iter().sum(),
                ChartMode::Cumulative => vals.last().copied().unwrap_or(0.0),
            };
            Some((p, total, vals.as_slice()))
        })
        .collect();
    series.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut shape = Shape::new().view_box(VIEW_WIDTH, VIEW_HEIGHT);

    // 1. Horizontal gridlines
    for &tick in &ticks {
        let y = value_to_y(tick, scale_max);
        let is_zero = tick == 0.0;
        let line_color = if is_zero {
            theme.border
        } else {
            theme.gridline
        };
        shape = shape.line([0.0, y], [VIEW_WIDTH, y], 1.0, LineCap::Butt, line_color);
    }

    // 2. Smooth area fills + strokes (plus clean single-period plateau when len == 1)
    for (provider, total, vals) in &series {
        if vals.is_empty() {
            continue;
        }
        let color = theme.provider_color(*provider);
        if vals.len() == 1 {
            let y = value_to_y(vals[0], scale_max);
            if *total > 0.0 {
                let clamp_y = y.min(VIEW_HEIGHT - 0.5);
                let area = Path::new()
                    .move_to([0.0, clamp_y])
                    .line_to([VIEW_WIDTH, clamp_y])
                    .line_to([VIEW_WIDTH, VIEW_HEIGHT])
                    .line_to([0.0, VIEW_HEIGHT])
                    .close();
                shape = shape.fill_path(&area, color.alpha(0.13));
            }
            shape = shape.line([0.0, y], [VIEW_WIDTH, y], stroke_w, LineCap::Round, color);
            continue;
        }
        let pts: Vec<Point> = vals
            .iter()
            .enumerate()
            .map(|(i, &v)| Point {
                x: i as f32 * step_x,
                y: value_to_y(v, scale_max),
            })
            .collect();
        let segs = smooth_curve(&pts);
        if segs.is_empty() {
            continue;
        }

        // Fill translucent area underneath when non-zero
        if *total > 0.0 {
            let clamp_y = |y: f32| y.min(VIEW_HEIGHT - 0.5);
            let mut area = Path::new().move_to([segs[0].from.x, clamp_y(segs[0].from.y)]);
            for seg in &segs {
                area = area.cubic_to(
                    [seg.c1.x, clamp_y(seg.c1.y)],
                    [seg.c2.x, clamp_y(seg.c2.y)],
                    [seg.to.x, clamp_y(seg.to.y)],
                );
            }
            area = area
                .line_to([VIEW_WIDTH, VIEW_HEIGHT])
                .line_to([0.0, VIEW_HEIGHT])
                .close();
            shape = shape.fill_path(&area, color.alpha(if props.compact { 0.16 } else { 0.13 }));
        }

        // Stroke the smooth curve
        let mut line = Path::new().move_to([segs[0].from.x, segs[0].from.y]);
        for seg in &segs {
            line = line.cubic_to(
                [seg.c1.x, seg.c1.y],
                [seg.c2.x, seg.c2.y],
                [seg.to.x, seg.to.y],
            );
        }
        shape = shape.stroke_path(&line, stroke_w, LineCap::Round, color);
    }

    // 3. Hover crosshair line
    if let Some(hover) = props.hover
        && hover.index < period_count
    {
        let hx = if period_count <= 1 {
            VIEW_WIDTH * 0.5
        } else {
            hover.index as f32 * step_x
        };
        shape = shape.line(
            [hx, PLOT_TOP],
            [hx, VIEW_HEIGHT],
            1.0,
            LineCap::Butt,
            theme.text_muted.alpha(0.45),
        );
    }

    let format_val = |v: f64| match props.metric {
        UsageMetric::Tokens => format_tokens_f64(v),
        UsageMetric::Cost => format_usd(v),
    };
    let format_axis_val = |v: f64| -> String {
        if v == 0.0 {
            return "0".to_string();
        }
        match props.metric {
            UsageMetric::Tokens => format_tokens_f64(v),
            UsageMetric::Cost => {
                let s = format_usd(v);
                if v >= 10.0 && s.ends_with(".00") {
                    s[..s.len() - 3].to_string()
                } else {
                    s
                }
            }
        }
    };

    let tick_labels: Vec<String> = ticks.iter().map(|&t| format_axis_val(t)).collect();
    let max_chars = tick_labels.iter().map(|s| s.len()).max().unwrap_or(2);
    let y_axis_w = if props.compact {
        ((max_chars as f32) * 6.0 + 6.0).clamp(26.0, 58.0)
    } else {
        ((max_chars as f32) * 6.8 + 8.0).clamp(32.0, 76.0)
    };
    let y_font_size = if props.compact { 9.5 } else { 10.5 };

    // Y-axis tick labels column (right-aligned, positioned to match Y coordinates)
    let plot_h = props.plot_height;
    let mut y_axis = el()
        .key(format!("{}-yaxis", props.key))
        .w(y_axis_w)
        .h(plot_h);
    for (ti, (&tick, label)) in ticks.iter().zip(tick_labels).enumerate() {
        let y_norm = value_to_y(tick, scale_max) / VIEW_HEIGHT;
        let top_px = (y_norm * plot_h - 6.0).clamp(0.0, plot_h - 12.0);
        y_axis = y_axis.child(
            row()
                .key(format!("ytick-{ti}"))
                .absolute(0.0, top_px)
                .w(y_axis_w - 4.0)
                .justify_end()
                .child(
                    text(label)
                        .font(tnum(y_font_size, 400.0, 12.0))
                        .color(theme.text_faint),
                ),
        );
    }

    let width_hint = props.plot_width_hint.max(120.0);
    let mut plot_box = el()
        .key(format!("{}-plot", props.key))
        .grow(1.0)
        .h(plot_h)
        .child(canvas(shape).w_full().h(plot_h));

    // Draw crisp hover dots on each active provider curve at the hovered X position
    if let Some(hover) = props.hover
        && hover.index < period_count
        && period_count > 0
    {
        let hx_px = if period_count <= 1 {
            width_hint * 0.5
        } else {
            (hover.index as f32 / (period_count - 1) as f32) * width_hint
        };
        for (provider, total, vals) in &series {
            if *total <= 0.0 {
                continue;
            }
            if let Some(&v) = vals.get(hover.index) {
                let y_norm = value_to_y(v, scale_max) / VIEW_HEIGHT;
                let hy_px = (y_norm * plot_h).clamp(3.0, plot_h - 3.0);
                plot_box = plot_box.child(
                    el().key(format!("{}-dot-{}", props.key, provider.id()))
                        .absolute(hx_px - 4.0, hy_px - 4.0)
                        .size(8.0, 8.0)
                        .radius(4.0)
                        .fill(theme.provider_color(*provider))
                        .border(1.5, theme.canvas),
                );
            }
        }
    }

    // Attach pointer move + hover leave for interactive crosshair & glass tooltip
    if period_count > 0 {
        plot_box = plot_box
            .on_pointer_move_local(move |s: &mut S, ev: PointerEvent, tx: &mut Tx| {
                let frac = (ev.x / width_hint).clamp(0.0, 1.0);
                let idx = if period_count <= 1 {
                    0
                } else {
                    ((frac * (period_count - 1) as f32).round() as usize).min(period_count - 1)
                };
                on_move(s, idx, ev.x, ev.y, tx);
            })
            .on_hover_change(move |s: &mut S, hovered: bool, tx: &mut Tx| {
                if !hovered {
                    on_leave(s, tx);
                }
            });
    }

    let tooltip_el = if let Some(hover) = props.hover
        && hover.index < period_count
    {
        let tip_w = if props.compact {
            if props.mode == ChartMode::Cumulative {
                172.0
            } else {
                160.0
            }
        } else if props.mode == ChartMode::Cumulative {
            204.0
        } else {
            188.0
        };
        let row_h = if props.compact { 17.5 } else { 20.0 };
        let tip_h = (if props.compact { 38.0 } else { 46.0 })
            + props.providers.len() as f32 * row_h
            + if props.providers.len() > 1 { 20.0 } else { 0.0 };
        let gap = if props.compact { 10.0 } else { 14.0 };
        let max_left = (width_hint - tip_w - 4.0).max(4.0);
        let left = if hover.local_x + gap + tip_w <= width_hint - 4.0 {
            hover.local_x + gap
        } else {
            (hover.local_x - gap - tip_w).clamp(4.0, max_left)
        };
        let top = (hover.local_y - tip_h * 0.35).clamp(2.0, (plot_h - tip_h - 4.0).max(2.0));

        let period_lbl = tooltip_labels.get(hover.index).cloned().unwrap_or_default();
        let tip_hdr_sz = if props.compact { 10.0 } else { 11.0 };
        let tip_row_sz = if props.compact { 10.5 } else { 11.5 };
        let tip_icon_sz = if props.compact { 11.0 } else { 12.0 };
        let tip_header = if props.mode == ChartMode::Cumulative {
            row()
                .w_full()
                .justify_between()
                .center_y()
                .gap(8.0)
                .child(
                    text(period_lbl)
                        .font(tnum(tip_hdr_sz, 500.0, 13.0))
                        .color(theme.text_muted),
                )
                .child(
                    text(if props.compact {
                        "Cumul."
                    } else {
                        "Cumulative"
                    })
                    .font(tnum(tip_hdr_sz - 0.5, 500.0, 12.5))
                    .color(theme.text_faint),
                )
        } else {
            row().w_full().center_y().child(
                text(period_lbl)
                    .font(tnum(tip_hdr_sz, 500.0, 13.0))
                    .color(theme.text_muted),
            )
        };

        let mut total_at_idx = 0.0;
        let mut tip_rows = col()
            .gap(if props.compact { 3.0 } else { 4.0 })
            .child(tip_header);

        for &provider in props.providers {
            let val = provider_values
                .get(&provider)
                .and_then(|vals| vals.get(hover.index))
                .copied()
                .unwrap_or(0.0);
            crate::usage::types::saturating_add_f64(&mut total_at_idx, val);
            tip_rows = tip_rows.child(
                row()
                    .w_full()
                    .justify_between()
                    .center_y()
                    .gap(8.0)
                    .child(
                        row()
                            .center_y()
                            .gap(5.0)
                            .child(provider_icon_el(
                                provider,
                                tip_icon_sz,
                                theme.text,
                                props.antigravity_img,
                            ))
                            .child(
                                text(provider.label())
                                    .font(tnum(tip_row_sz, 400.0, 14.0))
                                    .color(theme.text_muted),
                            ),
                    )
                    .child(
                        text(format_val(val))
                            .font(tnum(tip_row_sz, 500.0, 14.0))
                            .color(theme.text),
                    ),
            );
        }

        if props.providers.len() > 1 {
            tip_rows = tip_rows
                .child(
                    el().w_full()
                        .h(1.0)
                        .mt(1.5)
                        .mb(1.5)
                        .fill(theme.border_subtle),
                )
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .center_y()
                        .child(
                            text("Total")
                                .font(tnum(tip_row_sz, 500.0, 14.0))
                                .color(theme.text_muted),
                        )
                        .child(
                            text(format_val(total_at_idx))
                                .font(tnum(tip_row_sz, 600.0, 14.0))
                                .color(theme.text),
                        ),
                );
        }

        Some(
            el().key(format!("{}-tooltip", props.key))
                .absolute(y_axis_w + 4.0 + left, top)
                .w(tip_w)
                .px(if props.compact { 9.0 } else { 11.0 })
                .py(if props.compact { 7.0 } else { 9.0 })
                .radius(if props.compact { 8.0 } else { 10.0 })
                .continuous_corners()
                .fill(theme.surface_tooltip)
                .border(1.0, theme.border)
                .box_shadow(rune::Shadow {
                    y: 6.0,
                    blur: 18.0,
                    color: rune::Color::BLACK.alpha(0.32),
                    ..Default::default()
                })
                .child(tip_rows),
        )
    } else {
        None
    };

    // X-axis 3 labels: start, mid, end (matching T3 Code screenshot)
    let x_start = axis_labels.first().cloned().unwrap_or_default();
    let x_mid = if axis_labels.len() > 2 {
        axis_labels[axis_labels.len() / 2].clone()
    } else {
        String::new()
    };
    let x_end = if axis_labels.len() > 1 {
        axis_labels.last().cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let x_font_size = if props.compact { 9.5 } else { 10.0 };

    let x_axis = row()
        .w_full()
        .pl(y_axis_w + 4.0)
        .mt(if props.compact { 4.0 } else { 6.0 })
        .justify_between()
        .child(
            text(x_start)
                .font(tnum(x_font_size, 500.0, 12.0))
                .color(theme.text_faint),
        )
        .child(
            text(x_mid)
                .font(tnum(x_font_size, 500.0, 12.0))
                .color(theme.text_faint),
        )
        .child(
            text(x_end)
                .font(tnum(x_font_size, 500.0, 12.0))
                .color(theme.text_faint),
        );

    let mut chart_col = col()
        .key(props.key)
        .w_full()
        .child(row().w_full().gap(4.0).child(y_axis).child(plot_box))
        .child(x_axis);
    if let Some(tip) = tooltip_el {
        chart_col = chart_col.child(tip);
    }
    chart_col
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_chart_mode_handles_periodic_and_cumulative() {
        let empty: Vec<f64> = Vec::new();
        assert!(apply_chart_mode(&empty, ChartMode::Periodic).is_empty());
        assert!(apply_chart_mode(&empty, ChartMode::Cumulative).is_empty());

        let single = [42.5];
        assert_eq!(apply_chart_mode(&single, ChartMode::Periodic), vec![42.5]);
        assert_eq!(apply_chart_mode(&single, ChartMode::Cumulative), vec![42.5]);

        let series = [10.0, 0.0, 25.5, 0.0, 4.5];
        assert_eq!(apply_chart_mode(&series, ChartMode::Periodic), series);

        let cum = apply_chart_mode(&series, ChartMode::Cumulative);
        assert_eq!(cum, vec![10.0, 10.0, 35.5, 35.5, 40.0]);
        assert!((cum.last().copied().unwrap_or(0.0) - series.iter().sum::<f64>()).abs() < 1e-9);
        for pair in cum.windows(2) {
            assert!(pair[1] >= pair[0]);
        }
    }

    #[test]
    fn nice_scale_terminates_cleanly_on_subnormal_and_non_finite_peaks() {
        for bad in [
            0.0,
            -5.0,
            f64::NAN,
            f64::INFINITY,
            f64::from_bits(1),
            1.7e308,
            f64::MAX,
        ] {
            let (max, ticks) = nice_scale(bad, 3);
            assert!(max.is_finite());
            assert!(!ticks.is_empty());
            assert!(ticks.len() <= 33);
        }
        let (max, ticks) = nice_scale(13.5, 3);
        assert!(max >= 13.5);
        assert!(ticks.len() >= 2);
    }
}
