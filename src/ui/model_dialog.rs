use std::collections::BTreeSet;

use rune::{El, Image, ScrollSpec, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog};

use crate::usage::aggregate::merge_buckets;
use crate::usage::format::{format_percent, format_tokens, format_tokens_f64, format_usd};
use crate::usage::types::{
    ChartMode, ChartResolution, ModelTotals, UNASSIGNED_PROJECT_KEY, UsageBucket, UsageMetric,
    UsageWindow,
};

use super::chart::{ChartHover, ChartPeriods, ChartProps, render_provider_chart};
use super::icons::provider_icon_el;
use super::share_bar::{ShareSegment, render_share_bar};
use super::theme::{UsageTheme, tnum};

#[allow(clippy::too_many_arguments)]
pub fn build_model_dialog<S: 'static>(
    model: &ModelTotals,
    buckets: &[UsageBucket],
    selected_projects: &BTreeSet<String>,
    window: &UsageWindow,
    periods: &[String],
    hours: &[i64],
    metric: UsageMetric,
    chart_mode: ChartMode,
    plot_width_hint: f32,
    hover: Option<ChartHover>,
    antigravity_img: Option<&Image>,
    theme: &UsageTheme,
    layer: &mut Vec<El>,
    on_close: impl Fn(&mut S) + Clone + 'static,
    on_set_price: impl Fn(&mut S) + 'static,
    on_chart_move: impl Fn(&mut S, usize, f32, f32, &mut rune::Tx) + 'static,
    on_chart_leave: impl Fn(&mut S, &mut rune::Tx) + 'static,
) {
    let model_usage = merge_buckets(buckets, &BTreeSet::new(), |b| {
        b.provider == model.provider
            && b.model == model.model
            && (selected_projects.is_empty()
                || selected_projects.contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY)))
    });
    let cost_unknown = model.is_cost_unknown();
    let per_million = model.cost_per_million_tokens();
    let hit_rate = model.cache_hit_rate();

    let subtitle = if cost_unknown {
        model.provider.label().to_string()
    } else {
        format!(
            "{} · {} of cost",
            model.provider.label(),
            format_percent(model.cost_share)
        )
    };

    // 4-column KPI stat row
    let mut stats_row = row().w_full().gap(20.0);
    let stat_card = |key: &str, label: &str, value: String| {
        col()
            .key(key)
            .grow(1.0)
            .shrink()
            .gap(2.0)
            .child(
                text(label)
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            )
            .child(
                text(value)
                    .font(tnum(21.0, 600.0, 26.0))
                    .color(theme.text),
            )
    };

    stats_row = stats_row.child(stat_card(
        "stat-cost",
        "Cost",
        if cost_unknown {
            "Unpriced".to_string()
        } else {
            format_usd(model.cost_usd)
        },
    ));
    stats_row = stats_row.child(stat_card(
        "stat-tokens",
        "Tokens",
        format_tokens(model.total_tokens),
    ));
    if let Some(pm) = per_million {
        stats_row = stats_row.child(stat_card("stat-pm", "Per 1M tokens", format_usd(pm)));
    }
    if let Some(hr) = hit_rate {
        stats_row = stats_row.child(stat_card("stat-hit", "Cache hit", format_percent(hr)));
    }

    let providers = [model.provider];
    let chart_metric = if cost_unknown {
        UsageMetric::Tokens
    } else {
        metric
    };
    let include_year = window.since_day.get(..4) != window.until_day.get(..4);
    let chart_periods = match window.resolution {
        ChartResolution::Hour => ChartPeriods::Hours {
            hours,
            hourly: &model_usage.hourly,
        },
        ChartResolution::Day => ChartPeriods::Days {
            days: periods,
            daily: &model_usage.daily,
            include_year,
        },
        ChartResolution::Week => ChartPeriods::Weeks {
            weeks: periods,
            weekly: &model_usage.daily,
            include_year,
        },
        ChartResolution::Month => ChartPeriods::Months {
            months: periods,
            monthly: &model_usage.daily,
        },
    };
    let chart = render_provider_chart(
        ChartProps {
            key: "model-dialog-chart",
            providers: &providers,
            periods: chart_periods,
            metric: chart_metric,
            mode: chart_mode,
            plot_width_hint,
            plot_height: 180.0,
            hover,
            antigravity_img,
            compact: false,
        },
        theme,
        on_chart_move,
        on_chart_leave,
    );

    // Share bars
    let mut shares = col().w_full().gap(18.0);
    let mut top_bars = row().w_full().gap(24.0);
    if !cost_unknown {
        let cost_segs = [
            ShareSegment {
                label: "Input",
                value: model_usage.category_cost.input,
                color: theme.ink_mix(60.0),
            },
            ShareSegment {
                label: "Cache read",
                value: model_usage.category_cost.cache_read,
                color: theme.ink_mix(30.0),
            },
            ShareSegment {
                label: "Cache write",
                value: model_usage.category_cost.cache_write,
                color: theme.ink_mix(72.0),
            },
            ShareSegment {
                label: "Output",
                value: model_usage.category_cost.output,
                color: theme.ink_mix(100.0),
            },
            ShareSegment {
                label: "Other",
                value: if model_usage.category_cost.unsplit >= 0.005 {
                    model_usage.category_cost.unsplit
                } else {
                    0.0
                },
                color: theme.ink_mix(44.0),
            },
        ];
        if let Some(bar) = render_share_bar(
            "model-cost-bar",
            "Cost by type",
            &cost_segs,
            format_usd,
            None,
            theme,
        ) {
            top_bars = top_bars.child(col().grow(1.0).shrink().child(bar));
        }
    }
    let tok_segs = [
        ShareSegment {
            label: "Input",
            value: model.tokens.uncached_input_tokens as f64,
            color: theme.ink_mix(60.0),
        },
        ShareSegment {
            label: "Cache read",
            value: model.tokens.cached_input_tokens as f64,
            color: theme.ink_mix(30.0),
        },
        ShareSegment {
            label: "Cache write",
            value: model.tokens.cache_creation_tokens as f64,
            color: theme.ink_mix(72.0),
        },
        ShareSegment {
            label: "Output",
            value: model.tokens.output_tokens as f64,
            color: theme.ink_mix(100.0),
        },
    ];
    if let Some(bar) = render_share_bar(
        "model-tok-bar",
        "Tokens by type",
        &tok_segs,
        format_tokens_f64,
        None,
        theme,
    ) {
        top_bars = top_bars.child(col().grow(1.0).shrink().child(bar));
    }
    shares = shares.child(top_bars);

    if model_usage.speed_cost.fast + model_usage.speed_cost.ultrafast > 0.0 {
        let speed_segs = [
            ShareSegment {
                label: "Standard",
                value: model_usage.speed_cost.standard,
                color: theme.ink_mix(34.0),
            },
            ShareSegment {
                label: "Fast",
                value: model_usage.speed_cost.fast,
                color: theme.ink_mix(66.0),
            },
            ShareSegment {
                label: "Ultrafast",
                value: model_usage.speed_cost.ultrafast,
                color: theme.ink_mix(100.0),
            },
        ];
        let premium_aside = row()
            .center_y()
            .gap(4.0)
            .child(
                text("Premium")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            )
            .child(
                text(format_usd(model_usage.speed_cost.premium))
                    .font(tnum(11.5, 500.0, 15.0))
                    .color(theme.text),
            );
        if let Some(bar) = render_share_bar(
            "model-speed-bar",
            "Cost by speed",
            &speed_segs,
            format_usd,
            Some(premium_aside),
            theme,
        ) {
            shares = shares.child(bar);
        }
    }

    let badge_row = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(provider_icon_el(
            model.provider,
            18.0,
            theme.text,
            antigravity_img,
        ))
        .child(
            text(subtitle)
                .font(tnum(12.5, 400.0, 16.0))
                .color(theme.text_muted),
        );

    let footer_note = if model.unpriced_tokens > 0 {
        format!(
            "{} tokens have no known price",
            format_tokens(model.unpriced_tokens)
        )
    } else {
        "Override per-million USD rates or map an alias for this model".to_string()
    };

    let footer = row()
        .w_full()
        .pt(12.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border_subtle)
        .justify_between()
        .center_y()
        .child(
            text(footer_note)
                .font(tnum(11.5, 400.0, 15.0))
                .color(theme.text_muted),
        )
        .child(
            Button::new(if model.unpriced_tokens > 0 {
                "Set price"
            } else {
                "Custom price…"
            })
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(on_set_price)
            .build(&theme.kit),
        );

    let content = col()
        .key("model-dialog-scroll")
        .w_full()
        .max_h(560.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .px(18.0)
        .pb(18.0)
        .gap(20.0)
        .child(badge_row)
        .child(stats_row)
        .child(chart)
        .child(shares)
        .child(footer);

    Dialog::new("model-detail", &model.model)
        .open(true)
        .width(680.0)
        .fit()
        .child(content)
        .on_close(on_close)
        .build(&theme.kit, layer);
}

pub fn render_speed_premium(premium_usd: f64, theme: &UsageTheme) -> El {
    row()
        .center_y()
        .gap(4.0)
        .child(
            text("Premium")
                .font(tnum(12.0, 400.0, 16.0))
                .color(theme.text_muted),
        )
        .child(
            text(format_usd(premium_usd))
                .font(tnum(12.0, 500.0, 16.0))
                .color(theme.text),
        )
}

#[allow(dead_code)]
fn _keep_el_import(_: El) -> El {
    el()
}
