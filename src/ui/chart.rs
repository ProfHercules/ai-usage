use std::collections::HashMap;
use std::rc::Rc;

use rune::{
    El, Image, Key, KeyEvent, LineCap, Path, PointerEvent, Shape, Tx, canvas, col, el, row, text,
};

use crate::usage::format::{
    format_day_axis_with_year, format_day_short_with_year, format_hour_axis, format_hour_short,
    format_month_axis, format_month_short, format_tokens_f64, format_usd, format_week_short,
};
use crate::usage::types::{
    ChartMode, ChartResolution, ChartStacking, ChartStyle, DailyTotals, HourlyTotals, UsageMetric,
    UsageProviderKind, UsageWindow,
};

use super::icons::provider_icon_el;
use super::theme::{UsageTheme, num_font, ui_font};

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

const VIEW_WIDTH: f32 = 960.0;
const VIEW_HEIGHT: f32 = 240.0;
const PLOT_TOP_DESKTOP: f32 = 10.0;
const PLOT_TOP_COMPACT: f32 = 16.0;
const PLOT_BOTTOM: f32 = 16.0;
const BASELINE_Y: f32 = VIEW_HEIGHT - PLOT_BOTTOM;
const TICK_COUNT: usize = 3;

#[derive(Debug, Clone, Copy, Default)]
pub struct ChartHover {
    pub index: usize,
    pub local_x: f32,
    pub local_y: f32,
    pub keyboard: bool,
}

/// Stable stroke dash pattern per provider so each provider keeps the same visual identity
/// across Tokens, Cost, isolated focus, legend, tooltip, and popover views.
pub fn provider_dash_pattern(provider: UsageProviderKind) -> Option<(f32, f32)> {
    match provider {
        UsageProviderKind::Claude => None,
        UsageProviderKind::Codex => Some((14.0, 8.0)),
        UsageProviderKind::Antigravity => Some((4.0, 6.0)),
        UsageProviderKind::OpenCode => Some((10.0, 5.0)),
        UsageProviderKind::Grok => Some((7.0, 4.0)),
        UsageProviderKind::Pi => Some((18.0, 6.0)),
        UsageProviderKind::Muse => Some((3.0, 4.0)),
    }
}

/// Legend swatch matching either a provider's line stroke pattern (`Line`) or solid bar fill (`Bar`).
/// Keeps a constant 14pt slot width so provider labels align identically across chart styles.
pub fn render_series_swatch(
    provider: UsageProviderKind,
    color: rune::Color,
    style: ChartStyle,
) -> El {
    match style {
        ChartStyle::Line => render_series_line_swatch(provider, color),
        ChartStyle::Bar => row()
            .w(14.0)
            .h(10.0)
            .center()
            .child(el().size(9.0, 9.0).radius(2.0).fill(color)),
    }
}

/// Small 14x2.5px line swatch matching a provider's plotted stroke color and stable dash pattern.
pub fn render_series_line_swatch(provider: UsageProviderKind, color: rune::Color) -> El {
    match provider {
        UsageProviderKind::Claude => el().w(14.0).h(2.5).radius(1.25).fill(color),
        UsageProviderKind::Codex | UsageProviderKind::Pi => row()
            .w(14.0)
            .h(2.5)
            .center_y()
            .gap(2.0)
            .child(el().w(6.0).h(2.0).radius(1.0).fill(color))
            .child(el().w(6.0).h(2.0).radius(1.0).fill(color)),
        UsageProviderKind::Antigravity | UsageProviderKind::Muse => row()
            .w(14.0)
            .h(2.5)
            .center_y()
            .gap(2.5)
            .child(el().w(3.0).h(2.0).radius(1.0).fill(color))
            .child(el().w(3.0).h(2.0).radius(1.0).fill(color))
            .child(el().w(3.0).h(2.0).radius(1.0).fill(color)),
        UsageProviderKind::OpenCode | UsageProviderKind::Grok => row()
            .w(14.0)
            .h(2.5)
            .center_y()
            .gap(2.5)
            .child(el().w(8.0).h(2.0).radius(1.0).fill(color))
            .child(el().w(3.5).h(2.0).radius(1.0).fill(color)),
    }
}

fn format_tokens_axis(v: f64) -> String {
    let raw = format_tokens_f64(v);
    let Some(last) = raw.chars().last() else {
        return raw;
    };
    let (num_part, suffix) = if matches!(last, 'K' | 'M' | 'B' | 'T') {
        (&raw[..raw.len() - 1], &raw[raw.len() - 1..])
    } else {
        (raw.as_str(), "")
    };
    if num_part.contains('.') {
        let trimmed = num_part.trim_end_matches('0').trim_end_matches('.');
        format!("{trimmed}{suffix}")
    } else {
        raw
    }
}

const MIN_BAND_THICKNESS: f32 = 0.35;
const MIN_STACKED_STROKE_THICKNESS: f32 = 1.25;

/// Sample density per bucket interval, capped so total polyline samples stay ~50–100 points
/// across the 960-unit viewBox (smooth at Retina scale, tiny O(N) triangulation budget).
fn curve_steps_per_segment(period_count: usize) -> usize {
    let segs = period_count.saturating_sub(1).max(1);
    (72 / segs).clamp(2, 12)
}

/// Sample a non-negative series through its Fritsch–Carlson monotone cubic spline at uniform
/// `t` steps per bucket interval. Because `smooth_curve` spaces `c1.x`/`c2.x` at 1/3 and 2/3 of
/// each interval, every series evaluated with the same `steps` shares identical X coordinates,
/// and monotonicity guarantees `v(x) >= 0.0` everywhere so summed stacked bands never cross.
fn sample_non_negative_values(vals: &[f64], steps: usize) -> Vec<f64> {
    if vals.is_empty() {
        return Vec::new();
    }
    if vals.len() == 1 {
        return vec![vals[0].max(0.0)];
    }
    let steps = steps.max(1);
    let peak = vals.iter().copied().fold(0.0f64, f64::max);
    if peak <= 0.0 {
        return vec![0.0; (vals.len() - 1) * steps + 1];
    }
    let pts: Vec<Point> = vals
        .iter()
        .enumerate()
        .map(|(i, &v)| Point {
            x: i as f32,
            y: (v.max(0.0) / peak) as f32,
        })
        .collect();
    let segs = smooth_curve(&pts);
    let mut out = Vec::with_capacity(segs.len() * steps + 1);
    out.push(vals[0].max(0.0));
    for (seg_idx, seg) in segs.iter().enumerate() {
        let lo = vals[seg_idx].max(0.0).min(vals[seg_idx + 1].max(0.0));
        let hi = vals[seg_idx].max(0.0).max(vals[seg_idx + 1].max(0.0));
        for s in 1..=steps {
            if s == steps {
                out.push(vals[seg_idx + 1].max(0.0));
                continue;
            }
            let t = s as f32 / steps as f32;
            let u = 1.0 - t;
            let norm_y = u * u * u * seg.from.y
                + 3.0 * u * u * t * seg.c1.y
                + 3.0 * u * t * t * seg.c2.y
                + t * t * t * seg.to.y;
            let v = (norm_y as f64 * peak).clamp(lo, hi).max(0.0);
            out.push(v);
        }
    }
    out
}

/// Partition an x-monotone band (`y_upper[k] <= y_lower[k]`) into strictly-simple polygons.
/// Zero-thickness and sub-pixel slivers (`y_lower - y_upper < MIN_BAND_THICKNESS`) are omitted
/// and tapered to a single shared endpoint vertex so the polygon never has coincident edges,
/// self-intersections, or degenerate ear-clipping fallback fans.
fn build_stacked_band_polygons(xs: &[f32], y_upper: &[f32], y_lower: &[f32]) -> Vec<Vec<[f32; 2]>> {
    let n = xs.len().min(y_upper.len()).min(y_lower.len());
    if n < 2 {
        return Vec::new();
    }
    let mut polygons = Vec::new();
    let mut i = 0usize;
    while i < n {
        if y_lower[i] - y_upper[i] < MIN_BAND_THICKNESS {
            i += 1;
            continue;
        }
        let start = i;
        while i + 1 < n && y_lower[i + 1] - y_upper[i + 1] >= MIN_BAND_THICKNESS {
            i += 1;
        }
        let end = i;
        let has_left_pinch = start > 0;
        let has_right_pinch = end + 1 < n;
        let span = end - start + 1;
        let mut poly =
            Vec::with_capacity(span * 2 + usize::from(has_left_pinch) + usize::from(has_right_pinch));
        if has_left_pinch {
            let p = start - 1;
            poly.push([xs[p], 0.5 * (y_upper[p] + y_lower[p])]);
        }
        for k in start..=end {
            poly.push([xs[k], y_upper[k]]);
        }
        if has_right_pinch {
            let p = end + 1;
            poly.push([xs[p], 0.5 * (y_upper[p] + y_lower[p])]);
        }
        for k in (start..=end).rev() {
            poly.push([xs[k], y_lower[k]]);
        }
        if poly.len() >= 3 {
            polygons.push(poly);
        }
        i += 1;
    }
    polygons
}

/// Extract upper-edge stroke polylines for a stacked series. The bottom series keeps its full
/// continuous ridge; stacked upper series only stroke runs where their band separates cleanly
/// from the series beneath (`>= MIN_STACKED_STROKE_THICKNESS`), preventing zero/sliver series
/// from painting an overlapping multi-colored braid over the ridge below them.
fn build_stacked_stroke_runs(
    xs: &[f32],
    y_upper: &[f32],
    y_lower: &[f32],
    is_primary: bool,
) -> Vec<Vec<[f32; 2]>> {
    let n = xs.len().min(y_upper.len()).min(y_lower.len());
    if n < 2 {
        return Vec::new();
    }
    if is_primary {
        return vec![(0..n).map(|k| [xs[k], y_upper[k]]).collect()];
    }
    let mut runs = Vec::new();
    let mut i = 0usize;
    while i < n {
        if y_lower[i] - y_upper[i] < MIN_STACKED_STROKE_THICKNESS {
            i += 1;
            continue;
        }
        let start = i;
        while i + 1 < n && y_lower[i + 1] - y_upper[i + 1] >= MIN_STACKED_STROKE_THICKNESS {
            i += 1;
        }
        let end = i;
        let run_start = start.saturating_sub(1);
        let run_end = (end + 1).min(n - 1);
        if run_end > run_start {
            runs.push((run_start..=run_end).map(|k| [xs[k], y_upper[k]]).collect());
        }
        i += 1;
    }
    runs
}

fn stroke_dashed_polyline(
    mut shape: Shape,
    pts: &[[f32; 2]],
    dash_on: f32,
    dash_off: f32,
    width: f32,
    color: rune::Color,
) -> Shape {
    if pts.len() < 2 {
        return shape;
    }
    let mut drawing = true;
    let mut remaining = dash_on;
    let mut current_seg: Vec<[f32; 2]> = vec![pts[0]];

    for win in pts.windows(2) {
        let mut a = win[0];
        let b = win[1];
        loop {
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let seg_len = (dx * dx + dy * dy).sqrt();
            if seg_len <= 1e-4 {
                break;
            }
            if seg_len <= remaining {
                if drawing {
                    current_seg.push(b);
                }
                remaining -= seg_len;
                break;
            }
            let frac = remaining / seg_len;
            let mid = [a[0] + dx * frac, a[1] + dy * frac];
            if drawing {
                current_seg.push(mid);
                if current_seg.len() >= 2 {
                    shape = shape.stroke_with(current_seg, false, width, LineCap::Round, color);
                }
                current_seg = Vec::new();
                drawing = false;
                remaining = dash_off;
            } else {
                drawing = true;
                current_seg = vec![mid];
                remaining = dash_on;
            }
            a = mid;
        }
    }
    if drawing && current_seg.len() >= 2 {
        shape = shape.stroke_with(current_seg, false, width, LineCap::Round, color);
    }
    shape
}

struct PendingStroke {
    points: Vec<[f32; 2]>,
    dash: Option<(f32, f32)>,
    width: f32,
    color: rune::Color,
}

fn fill_circle_polygon(cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<[f32; 2]> {
    const N: usize = 20;
    (0..N)
        .map(|i| {
            let angle = (i as f32 / N as f32) * std::f32::consts::TAU;
            [cx + rx * angle.cos(), cy + ry * angle.sin()]
        })
        .collect()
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
    let count = count.max(1);
    let raw_step = peak / count as f64;
    let base_mag = 10f64.powf(raw_step.log10().floor());
    let mut best_step = 0.0f64;
    let mut best_max = f64::INFINITY;
    let mut best_ticks = 0usize;
    let min_ticks = count.min(2);
    let max_ticks = count + 1;

    for mag_scale in [0.1, 1.0, 10.0] {
        let mag = base_mag * mag_scale;
        if !mag.is_finite() || mag <= 0.0 {
            continue;
        }
        for &factor in &[1.0, 1.5, 2.0, 2.5, 5.0, 10.0] {
            let step = factor * mag;
            if !step.is_finite() || step <= 0.0 {
                continue;
            }
            let max = (peak / step).ceil() * step;
            if !max.is_finite() || max < peak {
                continue;
            }
            let n_ticks = (max / step).round() as usize;
            if n_ticks < min_ticks || n_ticks > max_ticks {
                continue;
            }
            let better = max < best_max - 1e-9
                || ((max - best_max).abs() <= 1e-9 && n_ticks == count && best_ticks != count);
            if better {
                best_max = max;
                best_step = step;
                best_ticks = n_ticks;
            }
        }
    }

    if best_step <= 0.0 || !best_max.is_finite() {
        return (peak, vec![0.0, peak]);
    }
    let tick_count = best_ticks.clamp(1, 32);
    let mut ticks = Vec::with_capacity(tick_count + 1);
    for i in 0..=tick_count {
        let v = (i as f64) * best_step;
        if !v.is_finite() {
            break;
        }
        ticks.push(v);
    }
    (best_max, ticks)
}

fn value_to_y(value: f64, max: f64, plot_top: f32) -> f32 {
    if max <= 0.0 {
        BASELINE_Y
    } else {
        let frac = (value / max).clamp(0.0, 1.0) as f32;
        BASELINE_Y - frac * (BASELINE_Y - plot_top)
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

fn rounded_bar_path(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    rx: f32,
    ry: f32,
    round_top: bool,
) -> Path {
    let bottom = y + h;
    if !round_top || rx <= 0.1 || ry <= 0.1 || w <= 0.2 || h <= 0.2 {
        return Path::new()
            .move_to([x, bottom])
            .line_to([x, y])
            .line_to([x + w, y])
            .line_to([x + w, bottom])
            .close();
    }
    let rx = rx.min(w * 0.5);
    let ry = ry.min(h * 0.5);
    const K: f32 = 0.552_284_8;
    let kx = rx * (1.0 - K);
    let ky = ry * (1.0 - K);
    Path::new()
        .move_to([x, bottom])
        .line_to([x, y + ry])
        .cubic_to([x, y + ky], [x + kx, y], [x + rx, y])
        .line_to([x + w - rx, y])
        .cubic_to([x + w - kx, y], [x + w, y + ky], [x + w, y + ry])
        .line_to([x + w, bottom])
        .close()
}

fn bucket_center_px(idx: usize, period_count: usize, width: f32, style: ChartStyle) -> f32 {
    if period_count <= 1 {
        return width * 0.5;
    }
    match style {
        ChartStyle::Line => (idx as f32 / (period_count - 1) as f32) * width,
        ChartStyle::Bar => ((idx as f32 + 0.5) / period_count as f32) * width,
    }
}

fn pointer_x_to_bucket(local_x: f32, width: f32, period_count: usize, style: ChartStyle) -> usize {
    if period_count <= 1 {
        return 0;
    }
    let frac = (local_x / width.max(1.0)).clamp(0.0, 1.0);
    match style {
        ChartStyle::Line => ((frac * (period_count - 1) as f32).round() as usize)
            .min(period_count - 1),
        ChartStyle::Bar => ((frac * period_count as f32).floor() as usize).min(period_count - 1),
    }
}

fn compute_chart_peak(
    series: &[(UsageProviderKind, f64, f64, &[f64])],
    period_count: usize,
    stacking: ChartStacking,
) -> f64 {
    if stacking == ChartStacking::Stacked && series.len() > 1 {
        let mut max_sum = 0.0f64;
        for i in 0..period_count {
            let mut sum = 0.0f64;
            for (_, total, _, vals) in series {
                if *total <= 0.0 {
                    continue;
                }
                if let Some(&v) = vals.get(i) {
                    crate::usage::types::saturating_add_f64(&mut sum, v.max(0.0));
                }
            }
            if sum > max_sum {
                max_sum = sum;
            }
        }
        max_sum
    } else {
        series
            .iter()
            .flat_map(|(_, _, _, vals)| vals.iter().copied())
            .fold(0.0f64, f64::max)
    }
}

pub struct ChartProps<'a> {
    pub key: &'a str,
    pub providers: &'a [UsageProviderKind],
    pub periods: ChartPeriods<'a>,
    pub metric: UsageMetric,
    pub mode: ChartMode,
    pub style: ChartStyle,
    pub stacking: ChartStacking,
    pub plot_width_hint: f32,
    pub plot_height: f32,
    pub hover: Option<ChartHover>,
    pub antigravity_img: Option<&'a Image>,
    pub compact: bool,
}

pub fn render_provider_chart<S: 'static>(
    props: ChartProps<'_>,
    theme: &UsageTheme,
    on_move: impl Fn(&mut S, usize, f32, f32, bool, &mut Tx) + Clone + 'static,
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

    let mut series: Vec<(UsageProviderKind, f64, f64, &[f64])> = props
        .providers
        .iter()
        .filter_map(|&p| {
            let vals = provider_values.get(&p)?;
            let total: f64 = match props.mode {
                ChartMode::Periodic => vals.iter().sum(),
                ChartMode::Cumulative => vals.last().copied().unwrap_or(0.0),
            };
            let series_peak = vals.iter().copied().fold(0.0f64, f64::max);
            Some((p, total, series_peak, vals.as_slice()))
        })
        .collect();
    series.sort_by(|a, b| b.1.total_cmp(&a.1));

    let effective_stacking = if series.iter().filter(|(_, t, _, _)| *t > 0.0).count() > 1 {
        props.stacking
    } else {
        ChartStacking::Unstacked
    };
    let peak = compute_chart_peak(&series, period_count, effective_stacking);
    let tick_target = if props.compact { 2 } else { TICK_COUNT };
    let (scale_max, ticks) = nice_scale(peak, tick_target);

    let step_x = if period_count < 2 {
        0.0
    } else {
        VIEW_WIDTH / (period_count - 1) as f32
    };

    let width_hint = props.plot_width_hint.max(120.0);
    let plot_h = props.plot_height.max(60.0);
    let plot_top = if props.compact {
        PLOT_TOP_COMPACT
    } else {
        PLOT_TOP_DESKTOP
    };
    let mut shape = Shape::new().view_box(VIEW_WIDTH, VIEW_HEIGHT);

    // 1. Horizontal gridlines
    for &tick in &ticks {
        let y = value_to_y(tick, scale_max, plot_top);
        let is_zero = tick == 0.0;
        let line_color = if is_zero {
            theme.border
        } else {
            theme.gridline
        };
        shape = shape.line([0.0, y], [VIEW_WIDTH, y], 1.0, LineCap::Butt, line_color);
    }

    // 2. Plot series as either lines (unstacked or stacked area) or bars (grouped or stacked).
    let mut sampled_curves: Vec<(bool, Vec<[f32; 2]>)> = Vec::new();
    let mut bar_columns: Vec<(f32, f32, f32)> = Vec::new();
    let mut hover_dots: Vec<(UsageProviderKind, f64)> = Vec::new();

    match props.style {
        ChartStyle::Line => {
            let steps = curve_steps_per_segment(period_count);
            let sample_count = if period_count >= 2 {
                (period_count - 1) * steps + 1
            } else {
                period_count
            };
            let xs: Vec<f32> = if sample_count >= 2 {
                (0..sample_count)
                    .map(|k| (k as f32 / (sample_count - 1) as f32) * VIEW_WIDTH)
                    .collect()
            } else {
                vec![VIEW_WIDTH * 0.5; sample_count]
            };

            let mut running_base = vec![0.0f64; period_count];
            let mut running_sampled = vec![0.0f64; sample_count];
            let mut pending_strokes: Vec<PendingStroke> = Vec::new();

            for (s_idx, (provider, total, series_peak, vals)) in series.iter().enumerate() {
                if vals.is_empty() || *total <= 0.0 {
                    continue;
                }
                let is_primary = s_idx == 0;
                let is_minor = !is_primary && peak > 0.0 && (*series_peak / peak) < 0.12;
                let color = theme.provider_color(*provider);
                let stroke_color = if is_minor { color.alpha(0.92) } else { color };
                let stroke_w = if effective_stacking == ChartStacking::Stacked {
                    if props.compact {
                        if is_primary { 1.7 } else { 1.35 }
                    } else if is_primary {
                        1.9
                    } else {
                        1.5
                    }
                } else if props.compact {
                    if is_primary { 2.0 } else { 1.6 }
                } else if is_primary {
                    2.1
                } else {
                    1.7
                };

                let upper_vals: Vec<f64> = if effective_stacking == ChartStacking::Stacked {
                    let mut upper = Vec::with_capacity(vals.len());
                    for (i, &v) in vals.iter().enumerate() {
                        let mut acc = running_base.get(i).copied().unwrap_or(0.0);
                        crate::usage::types::saturating_add_f64(&mut acc, v.max(0.0));
                        upper.push(acc);
                    }
                    running_base = upper.clone();
                    upper
                } else {
                    vals.to_vec()
                };

                if let Some(hover) = props.hover
                    && let Some(&v_top) = upper_vals.get(hover.index)
                {
                    let raw_v = vals.get(hover.index).copied().unwrap_or(0.0);
                    if effective_stacking == ChartStacking::Unstacked || raw_v > 0.0 {
                        hover_dots.push((*provider, v_top));
                    }
                }

                if upper_vals.len() == 1 {
                    let raw_v = vals[0];
                    if effective_stacking == ChartStacking::Unstacked || raw_v > 0.0 {
                        let y = value_to_y(upper_vals[0], scale_max, plot_top);
                        let rx = (4.5 / width_hint) * VIEW_WIDTH;
                        let ry = (4.5 / plot_h) * VIEW_HEIGHT;
                        shape = shape.fill(
                            fill_circle_polygon(VIEW_WIDTH * 0.5, y, rx, ry),
                            stroke_color,
                        );
                    }
                    continue;
                }

                let sampled_vals = sample_non_negative_values(vals, steps);
                let (y_lower, y_upper): (Vec<f32>, Vec<f32>) =
                    if effective_stacking == ChartStacking::Stacked {
                        let mut yl = Vec::with_capacity(sample_count);
                        let mut yu = Vec::with_capacity(sample_count);
                        for k in 0..sample_count {
                            let low_v = running_sampled[k];
                            let mut high_v = low_v;
                            crate::usage::types::saturating_add_f64(&mut high_v, sampled_vals[k]);
                            running_sampled[k] = high_v;
                            let low_y = value_to_y(low_v, scale_max, plot_top);
                            let high_y = value_to_y(high_v, scale_max, plot_top).min(low_y);
                            yl.push(low_y);
                            yu.push(high_y);
                        }
                        (yl, yu)
                    } else {
                        let yl = vec![BASELINE_Y; sample_count];
                        let yu: Vec<f32> = sampled_vals
                            .iter()
                            .map(|&v| value_to_y(v, scale_max, plot_top))
                            .collect();
                        (yl, yu)
                    };

                let upper_poly: Vec<[f32; 2]> =
                    xs.iter().zip(&y_upper).map(|(&x, &y)| [x, y]).collect();
                sampled_curves.push((is_primary, upper_poly.clone()));

                if effective_stacking == ChartStacking::Stacked {
                    let fill_alpha = if is_primary { 0.22 } else { 0.26 };
                    let fill_color = color.alpha(fill_alpha);
                    for poly in build_stacked_band_polygons(&xs, &y_upper, &y_lower) {
                        shape = shape.fill(poly, fill_color);
                    }
                    let dash = provider_dash_pattern(*provider);
                    for run in build_stacked_stroke_runs(&xs, &y_upper, &y_lower, is_primary) {
                        pending_strokes.push(PendingStroke {
                            points: run,
                            dash,
                            width: stroke_w,
                            color: stroke_color,
                        });
                    }
                } else {
                    if is_primary || !is_minor {
                        let fill_alpha = if is_primary { 0.11 } else { 0.05 };
                        let fill_color = color.alpha(fill_alpha);
                        for poly in build_stacked_band_polygons(&xs, &y_upper, &y_lower) {
                            shape = shape.fill(poly, fill_color);
                        }
                    }
                    pending_strokes.push(PendingStroke {
                        points: upper_poly,
                        dash: provider_dash_pattern(*provider),
                        width: stroke_w,
                        color: stroke_color,
                    });
                }
            }

            // Paint all strokes after fills so translucent upper bands never dull lower strokes.
            for stroke in pending_strokes {
                if let Some((dash_on, dash_off)) = stroke.dash {
                    shape = stroke_dashed_polyline(
                        shape,
                        &stroke.points,
                        dash_on,
                        dash_off,
                        stroke.width,
                        stroke.color,
                    );
                } else {
                    shape = shape.stroke_with(
                        stroke.points,
                        false,
                        stroke.width,
                        LineCap::Round,
                        stroke.color,
                    );
                }
            }

            // 3. Hover / keyboard-scrub vertical crosshair line for line charts
            if let Some(hover) = props.hover
                && hover.index < period_count
            {
                let hx = if period_count <= 1 {
                    VIEW_WIDTH * 0.5
                } else {
                    hover.index as f32 * step_x
                };
                shape = shape.line(
                    [hx, plot_top],
                    [hx, BASELINE_Y],
                    1.0,
                    LineCap::Butt,
                    theme.text_muted.alpha(0.45),
                );
            }
        }
        ChartStyle::Bar => {
            if period_count > 0 && scale_max > 0.0 {
                let slot_vb = VIEW_WIDTH / period_count as f32;
                let slot_px = width_hint / period_count as f32;
                let px_to_vb_x = VIEW_WIDTH / width_hint;
                let px_to_vb_y = VIEW_HEIGHT / plot_h;
                let plot_span_vb = (BASELINE_Y - plot_top).max(1.0);
                let min_bar_h_vb = (2.0 * px_to_vb_y).min(plot_span_vb * 0.25);
                let seam_vb = 1.0 * px_to_vb_y;
                let hovered_idx = props.hover.map(|h| h.index);

                // Subtle column highlight behind hovered bucket
                if let Some(h_idx) = hovered_idx
                    && h_idx < period_count
                {
                    let col_x = h_idx as f32 * slot_vb;
                    let col_path = rounded_bar_path(
                        col_x,
                        plot_top,
                        slot_vb,
                        plot_span_vb,
                        3.0 * px_to_vb_x,
                        3.0 * px_to_vb_y,
                        true,
                    );
                    shape = shape.fill_path(
                        &col_path,
                        theme.text.alpha(if theme.is_dark { 0.045 } else { 0.04 }),
                    );
                }

                let active_series: Vec<(UsageProviderKind, &[f64])> = series
                    .iter()
                    .filter(|(_, total, _, vals)| *total > 0.0 && !vals.is_empty())
                    .map(|(p, _, _, vals)| (*p, *vals))
                    .collect();

                if effective_stacking == ChartStacking::Stacked {
                    let frac = if period_count <= 14 {
                        0.60
                    } else if period_count <= 31 {
                        0.72
                    } else {
                        0.80
                    };
                    let bar_px = (slot_px * frac).clamp(3.0, 56.0);
                    let bar_w_vb = bar_px * px_to_vb_x;
                    let r_px = (bar_px * 0.22).clamp(1.5, 4.0);
                    let rx_vb = r_px * px_to_vb_x;
                    let ry_vb = r_px * px_to_vb_y;

                    for i in 0..period_count {
                        let non_zero: Vec<(UsageProviderKind, f64)> = active_series
                            .iter()
                            .filter_map(|&(p, vals)| {
                                let v = vals.get(i).copied().unwrap_or(0.0);
                                (v > 0.0).then_some((p, v))
                            })
                            .collect();
                        if non_zero.is_empty() {
                            continue;
                        }
                        let mut heights: Vec<f32> = non_zero
                            .iter()
                            .map(|&(_, v)| {
                                let raw = ((v / scale_max).clamp(0.0, 1.0) as f32) * plot_span_vb;
                                raw.max(min_bar_h_vb)
                            })
                            .collect();
                        let total_h: f32 = heights.iter().sum();
                        if total_h > plot_span_vb {
                            let compress = plot_span_vb / total_h;
                            for h in &mut heights {
                                *h *= compress;
                            }
                        }
                        let center_vb = (i as f32 + 0.5) * slot_vb;
                        let bar_x = center_vb - bar_w_vb * 0.5;
                        let dim = hovered_idx.is_some_and(|hi| hi != i);
                        let mut cur_bottom = BASELINE_Y;
                        let last_seg = non_zero.len() - 1;
                        for (seg_idx, (&(provider, _), seg_h)) in
                            non_zero.iter().zip(heights).enumerate()
                        {
                            let is_top = seg_idx == last_seg;
                            let seg_top = (cur_bottom - seg_h).max(plot_top);
                            let draw_top = if !is_top && seg_h > seam_vb * 3.0 {
                                seg_top + seam_vb * 0.5
                            } else {
                                seg_top
                            };
                            let draw_h = (cur_bottom - draw_top).max(0.5);
                            let mut fill = theme.provider_color(provider);
                            if dim {
                                fill = fill.alpha(0.72);
                            }
                            let path = rounded_bar_path(
                                bar_x, draw_top, bar_w_vb, draw_h, rx_vb, ry_vb, is_top,
                            );
                            shape = shape.fill_path(&path, fill);
                            cur_bottom = seg_top;
                        }
                        let bx0_px = (bar_x / VIEW_WIDTH) * width_hint;
                        let bx1_px = ((bar_x + bar_w_vb) / VIEW_WIDTH) * width_hint;
                        let top_y_px = (cur_bottom / VIEW_HEIGHT) * plot_h;
                        bar_columns.push((bx0_px, bx1_px, top_y_px));
                    }
                } else {
                    // Unstacked (grouped side-by-side) bars
                    let k = active_series.len().max(1);
                    let frac = if period_count <= 14 {
                        0.70
                    } else if period_count <= 31 {
                        0.78
                    } else {
                        0.84
                    };
                    let group_px = (slot_px * frac).clamp(4.0, 68.0);
                    let approx_bar_px = group_px / k as f32;
                    let inner_gap_px = if k <= 1 {
                        0.0
                    } else if approx_bar_px >= 8.0 {
                        2.0
                    } else if approx_bar_px >= 4.0 {
                        1.0
                    } else {
                        0.5
                    };
                    let bar_px =
                        ((group_px - inner_gap_px * (k - 1) as f32) / k as f32).max(1.5);
                    let total_group_px = bar_px * k as f32 + inner_gap_px * (k - 1) as f32;
                    let bar_w_vb = bar_px * px_to_vb_x;
                    let gap_vb = inner_gap_px * px_to_vb_x;
                    let total_group_vb = total_group_px * px_to_vb_x;
                    let r_px = (bar_px * 0.25).clamp(1.0, 3.5);
                    let rx_vb = r_px * px_to_vb_x;
                    let ry_vb = r_px * px_to_vb_y;

                    for i in 0..period_count {
                        let center_vb = (i as f32 + 0.5) * slot_vb;
                        let group_x0 = center_vb - total_group_vb * 0.5;
                        let dim = hovered_idx.is_some_and(|hi| hi != i);
                        let mut min_top_vb = BASELINE_Y;
                        let mut any_bar = false;
                        for (s_idx, &(provider, vals)) in active_series.iter().enumerate() {
                            let v = vals.get(i).copied().unwrap_or(0.0);
                            if v <= 0.0 {
                                continue;
                            }
                            any_bar = true;
                            let raw_h = ((v / scale_max).clamp(0.0, 1.0) as f32) * plot_span_vb;
                            let h_vb = raw_h.max(min_bar_h_vb).min(plot_span_vb);
                            let top_vb = (BASELINE_Y - h_vb).max(plot_top);
                            min_top_vb = min_top_vb.min(top_vb);
                            let bx = group_x0 + s_idx as f32 * (bar_w_vb + gap_vb);
                            let mut fill = theme.provider_color(provider);
                            if dim {
                                fill = fill.alpha(0.72);
                            }
                            let path =
                                rounded_bar_path(bx, top_vb, bar_w_vb, h_vb, rx_vb, ry_vb, true);
                            shape = shape.fill_path(&path, fill);
                        }
                        if any_bar {
                            let bx0_px = (group_x0 / VIEW_WIDTH) * width_hint;
                            let bx1_px = ((group_x0 + total_group_vb) / VIEW_WIDTH) * width_hint;
                            let top_y_px = (min_top_vb / VIEW_HEIGHT) * plot_h;
                            bar_columns.push((bx0_px, bx1_px, top_y_px));
                        }
                    }
                }
            }
        }
    }

    let format_val = |v: f64| match props.metric {
        UsageMetric::Tokens => format_tokens_f64(v),
        UsageMetric::Cost => format_usd(v),
    };
    let all_whole_dollars = ticks.iter().all(|&t| (t - t.round()).abs() < 1e-6);
    let format_axis_val = |v: f64| -> String {
        if v == 0.0 {
            return "0".to_string();
        }
        match props.metric {
            UsageMetric::Tokens => format_tokens_axis(v),
            UsageMetric::Cost => {
                let s = format_usd(v);
                if all_whole_dollars && s.ends_with(".00") {
                    s[..s.len() - 3].to_string()
                } else {
                    s
                }
            }
        }
    };

    let tick_labels: Vec<String> = ticks.iter().map(|&t| format_axis_val(t)).collect();
    let max_chars = tick_labels.iter().map(|s| s.len()).max().unwrap_or(2);
    let y_font_size = if props.compact { 11.0 } else { 12.0 };
    let y_axis_w = if props.compact {
        ((max_chars as f32) * 6.8 + 8.0).clamp(32.0, 64.0)
    } else {
        ((max_chars as f32) * 7.4 + 12.0).clamp(36.0, 80.0)
    };

    let mut y_axis = el()
        .key(format!("{}-yaxis", props.key))
        .w(y_axis_w)
        .h(plot_h);
    for (ti, (&tick, label)) in ticks.iter().zip(tick_labels).enumerate() {
        let y_norm = value_to_y(tick, scale_max, plot_top) / VIEW_HEIGHT;
        let top_px = (y_norm * plot_h - 8.0).clamp(0.0, plot_h - 16.0);
        y_axis = y_axis.child(
            row()
                .key(format!("ytick-{ti}"))
                .absolute(0.0, top_px)
                .w(y_axis_w - 8.0)
                .justify_end()
                .child(
                    text(label)
                        .font(num_font(y_font_size, 400.0, 16.0))
                        .color(theme.text_faint),
                ),
        );
    }

    let active_idx = props.hover.map(|h| h.index.min(period_count.saturating_sub(1)));
    let mode_word = match props.mode {
        ChartMode::Periodic => "periodic",
        ChartMode::Cumulative => "cumulative",
    };
    let a11y_summary = if let Some(idx) = active_idx {
        let lbl = tooltip_labels.get(idx).cloned().unwrap_or_default();
        let mut total_at_idx = 0.0;
        let mut parts = Vec::with_capacity(series.len());
        for (p, _, _, vals) in &series {
            let v = vals.get(idx).copied().unwrap_or(0.0);
            crate::usage::types::saturating_add_f64(&mut total_at_idx, v);
            parts.push(format!("{} {}", p.label(), format_val(v)));
        }
        if series.len() > 1 {
            format!(
                "{lbl} ({mode_word}): Total {}, {}",
                format_val(total_at_idx),
                parts.join(", ")
            )
        } else {
            format!("{lbl} ({mode_word}): {}", parts.join(", "))
        }
    } else {
        "No period selected. Use left and right arrow keys to inspect periods".to_string()
    };

    let mut plot_box = el()
        .key(format!("{}-plot", props.key))
        .role("slider")
        .label(match props.metric {
            UsageMetric::Cost => "Cost trend chart",
            UsageMetric::Tokens => "Token trend chart",
        })
        .a11y_value(a11y_summary)
        .range_value(
            active_idx.map_or(0.0, |i| (i + 1) as f64),
            0.0,
            period_count as f64,
        )
        .focusable(period_count > 0)
        .radius(4.0)
        .grow(1.0)
        .h(plot_h)
        .child(canvas(shape).w_full().h(plot_h));

    let chart_style = props.style;
    if chart_style == ChartStyle::Line
        && let Some(hover) = props.hover
        && hover.index < period_count
        && period_count > 0
    {
        let hx_px = bucket_center_px(hover.index, period_count, width_hint, chart_style);
        for (provider, v_top) in &hover_dots {
            let y_norm = value_to_y(*v_top, scale_max, plot_top) / VIEW_HEIGHT;
            let hy_px = (y_norm * plot_h).clamp(4.0, plot_h - 4.0);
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

    if period_count > 0 {
        let on_move_ptr = on_move.clone();
        let on_move_step = on_move.clone();
        let on_move_limit = on_move;
        let on_leave_rc = Rc::new(on_leave);
        let on_leave_hover = Rc::clone(&on_leave_rc);
        let on_leave_key = on_leave_rc;
        let current_idx_opt = active_idx;
        let is_keyboard_scrub = props.hover.is_some_and(|h| h.keyboard);
        plot_box = plot_box
            .on_pointer_move_local(move |s: &mut S, ev: PointerEvent, tx: &mut Tx| {
                let idx = pointer_x_to_bucket(ev.x, width_hint, period_count, chart_style);
                if current_idx_opt == Some(idx) && !is_keyboard_scrub {
                    tx.live_only();
                    return;
                }
                on_move_ptr(s, idx, ev.x, ev.y, false, tx);
            })
            .on_hover_change(move |s: &mut S, hovered: bool, tx: &mut Tx| {
                if !hovered && !is_keyboard_scrub && current_idx_opt.is_some() {
                    on_leave_hover(s, tx);
                } else {
                    tx.live_only();
                }
            })
            .on_key(move |s: &mut S, ev: &KeyEvent, tx: &mut Tx| {
                if is_keyboard_scrub && ev.key == Key::Tab {
                    on_leave_key(s, tx);
                    return false;
                }
                if is_keyboard_scrub && ev.key == Key::Escape {
                    on_leave_key(s, tx);
                    return true;
                }
                false
            })
            .on_step(move |s: &mut S, delta: i32, tx: &mut Tx| {
                let max_idx = period_count.saturating_sub(1);
                let next_idx = match current_idx_opt {
                    Some(cur) => (cur as i32 + delta).clamp(0, max_idx as i32) as usize,
                    None => if delta >= 0 { 0 } else { max_idx },
                };
                let lx = bucket_center_px(next_idx, period_count, width_hint, chart_style);
                on_move_step(s, next_idx, lx, plot_h * 0.35, true, tx);
            })
            .on_step_limit(move |s: &mut S, go_max: bool, tx: &mut Tx| {
                let next_idx = if go_max {
                    period_count.saturating_sub(1)
                } else {
                    0
                };
                let lx = bucket_center_px(next_idx, period_count, width_hint, chart_style);
                on_move_limit(s, next_idx, lx, plot_h * 0.35, true, tx);
            });
    }

    let tooltip_el = if let Some(hover) = props.hover
        && hover.index < period_count
    {
        let tip_font = if props.compact { 11.0 } else { 12.0 };
        let tip_lh = if props.compact { 15.0 } else { 16.0 };
        let tip_gap = if props.compact { 2.0 } else { 4.0 };
        let tip_py = if props.compact { 6.0 } else { 8.0 };

        let max_rows = if props.compact { 3 } else { series.len().max(1) };
        let shown_series = &series[..series.len().min(max_rows)];
        let overflow_series = &series[series.len().min(max_rows)..];
        let rendered_row_count = shown_series.len() + usize::from(!overflow_series.is_empty());

        let tip_w = if props.compact {
            if props.mode == ChartMode::Cumulative {
                218.0
            } else {
                204.0
            }
        } else if props.mode == ChartMode::Cumulative {
            242.0
        } else if props.metric == UsageMetric::Cost {
            222.0
        } else {
            202.0
        };
        let row_h = tip_lh + tip_gap;
        let tip_h = tip_py * 2.0
            + 2.0
            + tip_lh
            + rendered_row_count as f32 * row_h
            + if series.len() > 1 {
                tip_lh + tip_gap * 2.0 + 7.0
            } else {
                0.0
            };
        let hx_px = bucket_center_px(hover.index, period_count, width_hint, chart_style);
        let gap = if chart_style == ChartStyle::Bar {
            (width_hint / period_count.max(1) as f32 * 0.5 + 8.0).clamp(12.0, 40.0)
        } else {
            12.0
        };
        let max_left = (width_hint - tip_w - 4.0).max(4.0);
        let fits_right = hx_px + gap + tip_w <= width_hint - 4.0;
        let primary_left = if fits_right {
            (hx_px + gap).clamp(4.0, max_left)
        } else {
            (hx_px - gap - tip_w).clamp(4.0, max_left)
        };
        let top_min = if props.compact { 2.0 } else { 4.0 };
        let top_max = (plot_h - tip_h - top_min).max(top_min);
        let baseline_px = (BASELINE_Y / VIEW_HEIGHT) * plot_h;

        // Evaluate candidate positions on the clear side of the crosshair against the plotted
        // curves or bar envelopes so the tooltip rests in clear space without obscuring data.
        let has_geometry = !sampled_curves.is_empty() || !bar_columns.is_empty();
        let (left, top) = if has_geometry && scale_max > 0.0 && period_count > 1 {
            let mut x_candidates = vec![primary_left];
            if !props.compact {
                let far_left = if fits_right { max_left } else { 4.0 };
                let span = (far_left - primary_left).abs();
                if span >= 24.0 {
                    for step in 1..=6 {
                        let frac = step as f32 / 6.0;
                        x_candidates.push(primary_left + (far_left - primary_left) * frac);
                    }
                }
            }
            let y_candidates: Vec<f32> = if props.compact {
                vec![top_min, top_max]
            } else {
                vec![top_min, (top_min + top_max) * 0.5, top_max]
            };

            let mut best = (primary_left, top_min);
            let mut best_score = f32::INFINITY;
            const PAD_X: f32 = 4.0;
            const PAD_Y: f32 = 6.0;
            for &cx in &x_candidates {
                let x0 = (cx - PAD_X).max(0.0);
                let x1 = (cx + tip_w + PAD_X).min(width_hint);
                for &cy in &y_candidates {
                    let y0 = cy - PAD_Y;
                    let y1 = cy + tip_h + PAD_Y;
                    let mut penalty = 0.0f32;
                    for (is_primary, poly) in &sampled_curves {
                        let weight = if *is_primary { 1.4 } else { 0.85 };
                        for &[vx, vy] in poly {
                            let sx = (vx / VIEW_WIDTH) * width_hint;
                            if sx < x0 || sx > x1 {
                                continue;
                            }
                            let sy = (vy / VIEW_HEIGHT) * plot_h;
                            if sy >= y0 && sy <= y1 {
                                let center_dist =
                                    ((sy - (cy + tip_h * 0.5)).abs() / (tip_h * 0.5 + PAD_Y))
                                        .clamp(0.0, 1.0);
                                penalty += weight * (100.0 + 40.0 * (1.0 - center_dist));
                            }
                        }
                    }
                    for &(bx0, bx1, b_top) in &bar_columns {
                        let ox = (x1.min(bx1) - x0.max(bx0)).max(0.0);
                        let oy = (y1.min(baseline_px) - y0.max(b_top)).max(0.0);
                        if ox > 0.0 && oy > 0.0 {
                            penalty += ox * oy * 2.0 + 120.0;
                        }
                    }
                    // Gentle tie-breakers: stay close to the crosshair and prefer upper clear air.
                    penalty += 0.05 * (cx - primary_left).abs();
                    penalty += 0.02 * (cy - top_min);
                    if penalty < best_score {
                        best_score = penalty;
                        best = (cx, cy);
                    }
                }
            }
            best
        } else {
            (primary_left, top_min)
        };

        let period_lbl = tooltip_labels.get(hover.index).cloned().unwrap_or_default();
        let tip_header = if props.mode == ChartMode::Cumulative {
            row()
                .w_full()
                .justify_between()
                .center_y()
                .gap(8.0)
                .child(
                    text(period_lbl)
                        .font(num_font(tip_font, 500.0, tip_lh))
                        .color(theme.text_muted),
                )
                .child(
                    text("Cumulative")
                        .font(ui_font(11.0, 400.0, tip_lh))
                        .color(theme.text_faint),
                )
        } else {
            row().w_full().center_y().child(
                text(period_lbl)
                    .font(num_font(tip_font, 500.0, tip_lh))
                    .color(theme.text_muted),
            )
        };

        let mut total_at_idx = 0.0;
        let mut tip_rows = col().w_full().gap(tip_gap).child(tip_header);

        for (provider, _, _, vals) in shown_series {
            let val = vals.get(hover.index).copied().unwrap_or(0.0);
            crate::usage::types::saturating_add_f64(&mut total_at_idx, val);
            let p_color = theme.provider_color(*provider);
            tip_rows = tip_rows.child(
                row()
                    .w_full()
                    .justify_between()
                    .center_y()
                    .gap(10.0)
                    .child(
                        row()
                            .center_y()
                            .gap(6.0)
                            .shrink()
                            .min_w(0.0)
                            .child(render_series_swatch(*provider, p_color, chart_style))
                            .child(provider_icon_el(
                                *provider,
                                if props.compact { 12.0 } else { 14.0 },
                                p_color,
                                props.antigravity_img,
                            ))
                            .child(
                                text(provider.label())
                                    .font(ui_font(tip_font, 400.0, tip_lh))
                                    .color(theme.text_muted)
                                    .truncate(),
                            ),
                    )
                    .child(
                        text(format_val(val))
                            .font(num_font(tip_font, 500.0, tip_lh))
                            .color(theme.text),
                    ),
            );
        }

        if !overflow_series.is_empty() {
            let mut other_val = 0.0;
            for (_, _, _, vals) in overflow_series {
                let v = vals.get(hover.index).copied().unwrap_or(0.0);
                crate::usage::types::saturating_add_f64(&mut other_val, v);
                crate::usage::types::saturating_add_f64(&mut total_at_idx, v);
            }
            tip_rows = tip_rows.child(
                row()
                    .w_full()
                    .justify_between()
                    .center_y()
                    .gap(10.0)
                    .child(
                        text("Other providers")
                            .font(ui_font(tip_font, 400.0, tip_lh))
                            .color(theme.text_muted),
                    )
                    .child(
                        text(format_val(other_val))
                            .font(num_font(tip_font, 500.0, tip_lh))
                            .color(theme.text),
                    ),
            );
        }

        if series.len() > 1 {
            tip_rows = tip_rows
                .child(el().w_full().h(1.0).mt(2.0).mb(2.0).fill(theme.border_subtle))
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .center_y()
                        .child(
                            text("Total")
                                .font(ui_font(tip_font, 500.0, tip_lh))
                                .color(theme.text_muted),
                        )
                        .child(
                            text(format_val(total_at_idx))
                                .font(num_font(tip_font, 500.0, tip_lh))
                                .color(theme.text),
                        ),
                );
        }

        let mut tip_box = el()
            .key(format!("{}-tooltip", props.key))
            .absolute(y_axis_w + 4.0 + left, top)
            .w(tip_w)
            .px(if props.compact { 10.0 } else { 12.0 })
            .py(tip_py)
            .radius(8.0)
            .continuous_corners()
            .fill(theme.surface_tooltip)
            .border(1.0, theme.border);
        if !theme.is_dark {
            tip_box = tip_box.box_shadow(rune::Shadow {
                y: 8.0,
                blur: 24.0,
                color: rune::Color::BLACK.alpha(0.08),
                ..Default::default()
            });
        }
        Some(tip_box.child(tip_rows))
    } else {
        None
    };

    // Place X-axis labels at the exact plotted x-coordinates of their data buckets.
    let x_font_size = if props.compact { 11.0 } else { 12.0 };
    let tick_indices: Vec<usize> = match period_count {
        0 => Vec::new(),
        1 => vec![0],
        2 => vec![0, 1],
        n => vec![0, (n - 1) / 2, n - 1],
    };

    let mut x_axis_inner = el().w_full().h(16.0);
    for (pos_i, &idx) in tick_indices.iter().enumerate() {
        let Some(lbl) = axis_labels.get(idx) else {
            continue;
        };
        let label_w = ((lbl.len() as f32) * (x_font_size * 0.62) + 8.0).max(40.0);
        let x_px = bucket_center_px(idx, period_count, width_hint, chart_style);
        let (left_px, align_el) = if period_count == 1 {
            let l = (x_px - label_w * 0.5).clamp(0.0, (width_hint - label_w).max(0.0));
            (
                l,
                row().w(label_w).center().child(
                    text(lbl.clone())
                        .font(num_font(x_font_size, 400.0, 16.0))
                        .color(theme.text_faint),
                ),
            )
        } else if pos_i == 0 {
            (
                0.0,
                row().w(label_w).justify_start().child(
                    text(lbl.clone())
                        .font(num_font(x_font_size, 400.0, 16.0))
                        .color(theme.text_faint),
                ),
            )
        } else if pos_i + 1 == tick_indices.len() {
            let l = (width_hint - label_w).max(0.0);
            (
                l,
                row().w(label_w).justify_end().child(
                    text(lbl.clone())
                        .font(num_font(x_font_size, 400.0, 16.0))
                        .color(theme.text_faint),
                ),
            )
        } else {
            let l = (x_px - label_w * 0.5).clamp(0.0, (width_hint - label_w).max(0.0));
            (
                l,
                row().w(label_w).center().child(
                    text(lbl.clone())
                        .font(num_font(x_font_size, 400.0, 16.0))
                        .color(theme.text_faint),
                ),
            )
        };
        x_axis_inner = x_axis_inner.child(
            el().key(format!("{}-xtick-{idx}", props.key))
                .absolute(left_px, 0.0)
                .child(align_el),
        );
    }

    let x_axis = row()
        .w_full()
        .pl(y_axis_w + 4.0)
        .mt(8.0)
        .child(x_axis_inner);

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
            f64::MIN_POSITIVE,
            f64::MAX,
        ] {
            let (max, ticks) = nice_scale(bad, 3);
            assert!(!ticks.is_empty());
            assert!(ticks.len() <= 33);
            if bad.is_finite() && bad > 0.0 {
                assert!(max >= bad || max == bad);
            }
        }
    }

    #[test]
    fn nice_scale_keeps_tight_consistent_ceilings_across_main_and_compact() {
        let (main_cost, _) = nice_scale(2790.00, 3);
        let (pop_cost, pop_ticks) = nice_scale(2790.00, 2);
        assert_eq!(main_cost, 3000.0);
        assert_eq!(pop_cost, 3000.0);
        assert_eq!(pop_ticks, vec![0.0, 1500.0, 3000.0]);

        let (iso_max, iso_ticks) = nice_scale(62_000_000.0, 3);
        assert_eq!(iso_max, 75_000_000.0);
        assert_eq!(iso_ticks, vec![0.0, 25_000_000.0, 50_000_000.0, 75_000_000.0]);

        let (tok_max, tok_ticks) = nice_scale(5_200_000_000.0, 3);
        assert_eq!(tok_max, 6_000_000_000.0);
        assert_eq!(tok_ticks, vec![0.0, 2_000_000_000.0, 4_000_000_000.0, 6_000_000_000.0]);
    }

    #[test]
    fn compute_chart_peak_sums_buckets_when_stacked() {
        let a = [10.0, 40.0, 20.0];
        let b = [25.0, 35.0, 5.0];
        let series = vec![
            (UsageProviderKind::Claude, 70.0, 40.0, a.as_slice()),
            (UsageProviderKind::Codex, 65.0, 35.0, b.as_slice()),
        ];
        assert_eq!(compute_chart_peak(&series, 3, ChartStacking::Unstacked), 40.0);
        assert_eq!(compute_chart_peak(&series, 3, ChartStacking::Stacked), 75.0);
    }

    #[test]
    fn bar_bucket_geometry_centers_and_hit_tests_slots() {
        assert_eq!(bucket_center_px(0, 4, 400.0, ChartStyle::Bar), 50.0);
        assert_eq!(bucket_center_px(3, 4, 400.0, ChartStyle::Bar), 350.0);
        assert_eq!(pointer_x_to_bucket(10.0, 400.0, 4, ChartStyle::Bar), 0);
        assert_eq!(pointer_x_to_bucket(105.0, 400.0, 4, ChartStyle::Bar), 1);
        assert_eq!(pointer_x_to_bucket(399.0, 400.0, 4, ChartStyle::Bar), 3);
    }

    fn segments_strictly_intersect(a: [f32; 2], b: [f32; 2], c: [f32; 2], d: [f32; 2]) -> bool {
        let orient = |p: [f32; 2], q: [f32; 2], r: [f32; 2]| {
            (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])
        };
        let o1 = orient(a, b, c);
        let o2 = orient(a, b, d);
        let o3 = orient(c, d, a);
        let o4 = orient(c, d, b);
        (o1 * o2 < -1e-4) && (o3 * o4 < -1e-4)
    }

    /// Mirrors `rune_core::shape::triangulate` and asserts it ear-clips cleanly WITHOUT
    /// ever hitting the non-simple triangle-fan fallback (`misses > 2 * m`).
    fn assert_clean_simple_ear_clip(points: &[[f32; 2]]) {
        let n = points.len();
        assert!(n >= 3, "polygon must have at least 3 vertices, got {n}");
        for i in 0..n {
            let a = points[i];
            let b = points[(i + 1) % n];
            let dist_sq = (b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2);
            assert!(
                dist_sq > 1e-4,
                "duplicate consecutive vertices at {i}: {a:?} -> {b:?}"
            );
        }
        // Check non-adjacent edge pairs for self-intersection.
        for i in 0..n {
            let a = points[i];
            let b = points[(i + 1) % n];
            for j in (i + 2)..n {
                if i == 0 && j + 1 == n {
                    continue;
                }
                let c = points[j];
                let d = points[(j + 1) % n];
                assert!(
                    !segments_strictly_intersect(a, b, c, d),
                    "self-intersecting edges ({i}->{}, {j}->{})",
                    (i + 1) % n,
                    (j + 1) % n
                );
            }
        }
        let area: f32 = (0..n)
            .map(|i| {
                let (a, b) = (points[i], points[(i + 1) % n]);
                a[0] * b[1] - b[0] * a[1]
            })
            .sum();
        assert!(area.abs() > 1e-2, "degenerate polygon area: {area}");
        let ccw = area > 0.0;
        let cross = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| {
            let v = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
            if ccw { v } else { -v }
        };
        let mut ring: Vec<usize> = (0..n).collect();
        let mut misses = 0usize;
        let mut i = 0usize;
        let mut tri_count = 0usize;
        while ring.len() > 3 {
            let m = ring.len();
            let (ia, ib, ic) = (ring[(i + m - 1) % m], ring[i % m], ring[(i + 1) % m]);
            let (a, b, c) = (points[ia], points[ib], points[ic]);
            let convex = cross(a, b, c) > 0.0;
            let empty = convex
                && ring.iter().all(|&k| {
                    k == ia || k == ib || k == ic || {
                        let p = points[k];
                        !(cross(a, b, p) >= 0.0
                            && cross(b, c, p) >= 0.0
                            && cross(c, a, p) >= 0.0)
                    }
                });
            if empty || (misses >= m && cross(a, b, c) == 0.0) {
                if empty {
                    tri_count += 1;
                }
                ring.remove(i % m);
                misses = 0;
                i %= ring.len();
            } else {
                misses += 1;
                assert!(
                    misses <= 2 * m,
                    "ear-clipper hit non-simple fan fallback with {m} vertices left (start n={n})"
                );
                i = (i + 1) % m;
            }
        }
        tri_count += 1;
        assert!(tri_count >= 1);
    }

    #[test]
    fn sample_non_negative_values_preserves_knots_and_non_negativity() {
        let vals = [0.0, 0.0, 5_300_000_000.0, 1_300_000_000.0, 0.0, 900_000_000.0, 0.0];
        let steps = curve_steps_per_segment(vals.len());
        let sampled = sample_non_negative_values(&vals, steps);
        assert_eq!(sampled.len(), (vals.len() - 1) * steps + 1);
        for (i, &expected) in vals.iter().enumerate() {
            assert!((sampled[i * steps] - expected).abs() < 1e-3);
        }
        for &v in &sampled {
            assert!(v >= 0.0 && v.is_finite());
        }
        // Zero-to-zero segment must stay identically zero.
        for &v in &sampled[0..=steps] {
            assert_eq!(v, 0.0);
        }
    }

    #[test]
    fn stacked_band_polygons_never_self_intersect_or_hit_ear_clip_fallback() {
        // A steep five-provider peak. One provider spikes on the third day while the minor
        // providers stay at zero or at tiny values, then grow over the next days.
        let datasets: &[&[&[f64]]] = &[
            &[
                &[1.0e9, 3.2e9, 4.8e9, 1.4e9, 0.7e9, 0.9e9, 0.5e9],
                &[0.0, 0.0, 0.0, 0.2e9, 0.6e9, 0.8e9, 0.45e9],
                &[0.0, 0.02e9, 0.03e9, 0.04e9, 0.09e9, 0.15e9, 0.07e9],
                &[0.0, 0.0, 0.02e9, 0.01e9, 0.0, 0.06e9, 0.03e9],
                &[0.004e9, 0.0, 0.0, 0.0, 0.03e9, 0.0, 0.02e9],
            ],
            // Intermittent zero spikes + single-bucket spikes at left, middle, right edges.
            &[
                &[100.0, 0.0, 200.0, 0.0, 150.0, 0.0, 80.0],
                &[50.0, 0.0, 0.0, 120.0, 0.0, 0.0, 40.0],
                &[0.0, 0.0, 5.0, 0.0, 0.0, 0.0, 0.0],
            ],
        ];

        for series_set in datasets {
            let period_count = series_set[0].len();
            let steps = curve_steps_per_segment(period_count);
            let sample_count = (period_count - 1) * steps + 1;
            let xs: Vec<f32> = (0..sample_count)
                .map(|k| (k as f32 / (sample_count - 1) as f32) * VIEW_WIDTH)
                .collect();
            let peak: f64 = (0..period_count)
                .map(|i| series_set.iter().map(|s| s[i]).sum::<f64>())
                .fold(0.0, f64::max);
            let (scale_max, _) = nice_scale(peak, TICK_COUNT);

            let mut running = vec![0.0f64; sample_count];
            for (s_idx, vals) in series_set.iter().enumerate() {
                let sampled = sample_non_negative_values(vals, steps);
                let mut yl = Vec::with_capacity(sample_count);
                let mut yu = Vec::with_capacity(sample_count);
                for k in 0..sample_count {
                    let lo = running[k];
                    let hi = lo + sampled[k];
                    running[k] = hi;
                    let low_y = value_to_y(lo, scale_max, PLOT_TOP_DESKTOP);
                    let high_y = value_to_y(hi, scale_max, PLOT_TOP_DESKTOP).min(low_y);
                    assert!(high_y <= low_y);
                    yl.push(low_y);
                    yu.push(high_y);
                }
                let polys = build_stacked_band_polygons(&xs, &yu, &yl);
                for poly in &polys {
                    assert!(poly.len() <= 220, "vertex budget exceeded: {}", poly.len());
                    assert_clean_simple_ear_clip(poly);
                }
                let runs = build_stacked_stroke_runs(&xs, &yu, &yl, s_idx == 0);
                for run in &runs {
                    assert!(run.len() >= 2);
                }
            }
        }
    }

    #[test]
    fn stacked_band_polygons_scale_to_52_weeks_7_providers() {
        let period_count = 52usize;
        let steps = curve_steps_per_segment(period_count);
        let sample_count = (period_count - 1) * steps + 1;
        let xs: Vec<f32> = (0..sample_count)
            .map(|k| (k as f32 / (sample_count - 1) as f32) * VIEW_WIDTH)
            .collect();
        let mut all_series = Vec::new();
        for p in 0..7usize {
            let vals: Vec<f64> = (0..period_count)
                .map(|i| {
                    if (i + p) % 5 == 0 {
                        0.0
                    } else {
                        ((i * 17 + p * 31) % 100) as f64 * (10.0f64.powi((6 - p) as i32 / 2))
                    }
                })
                .collect();
            all_series.push(vals);
        }
        let peak: f64 = (0..period_count)
            .map(|i| all_series.iter().map(|s| s[i]).sum::<f64>())
            .fold(0.0, f64::max);
        let (scale_max, _) = nice_scale(peak, TICK_COUNT);
        let mut running = vec![0.0f64; sample_count];
        for vals in &all_series {
            let sampled = sample_non_negative_values(vals, steps);
            let mut yl = Vec::with_capacity(sample_count);
            let mut yu = Vec::with_capacity(sample_count);
            for k in 0..sample_count {
                let lo = running[k];
                let hi = lo + sampled[k];
                running[k] = hi;
                let low_y = value_to_y(lo, scale_max, PLOT_TOP_DESKTOP);
                let high_y = value_to_y(hi, scale_max, PLOT_TOP_DESKTOP).min(low_y);
                yl.push(low_y);
                yu.push(high_y);
            }
            for poly in build_stacked_band_polygons(&xs, &yu, &yl) {
                assert!(poly.len() <= 220, "vertex budget exceeded: {}", poly.len());
                assert_clean_simple_ear_clip(&poly);
            }
        }
    }
}
