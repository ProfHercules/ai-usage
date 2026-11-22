use std::collections::{BTreeMap, BTreeSet};

use rune::{El, Image, ScrollSpec, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog};

use crate::usage::format::{format_percent, format_tokens, format_tokens_f64, format_usd};
use crate::usage::types::{
    CategoryCost, ChartMode, DailyTotals, HourlyTotals, ModelTotals, PeriodProviderValue,
    SpeedCost, UNASSIGNED_PROJECT_KEY, UsageBucket, UsageMetric, UsageProviderKind, UsageWindow,
};

use super::chart::{ChartHover, ChartPeriods, ChartProps, render_provider_chart};
use super::icons::provider_icon_el;
use super::share_bar::{ShareSegment, render_share_bar};
use super::theme::{UsageTheme, tnum};

struct ModelDetailUsage {
    daily: Vec<DailyTotals>,
    hourly: Vec<HourlyTotals>,
    category_cost: CategoryCost,
    speed_cost: SpeedCost,
}

fn summarize_model_buckets(
    buckets: &[UsageBucket],
    provider: UsageProviderKind,
    model_name: &str,
    selected_projects: &BTreeSet<String>,
) -> ModelDetailUsage {
    let mut category_cost = CategoryCost::default();
    let mut speed_cost = SpeedCost::default();
    let mut by_day: BTreeMap<&str, (f64, u64)> = BTreeMap::new();
    let mut by_hour: BTreeMap<i64, (f64, u64)> = BTreeMap::new();

    for b in buckets {
        if b.provider != provider || b.model != model_name {
            continue;
        }
        if !selected_projects.is_empty()
            && !selected_projects.contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY))
        {
            continue;
        }
        let tokens = b.totals.total_tokens();
        category_cost.add_assign(b.category_cost);
        speed_cost.add_assign(b.speed_cost);

        let d = by_day.entry(b.day.as_str()).or_insert((0.0, 0));
        crate::usage::types::saturating_add_f64(&mut d.0, b.cost_usd);
        d.1 = d.1.saturating_add(tokens);

        if let Some(hour_ms) = b.hour_start_ms {
            let h = by_hour.entry(hour_ms).or_insert((0.0, 0));
            crate::usage::types::saturating_add_f64(&mut h.0, b.cost_usd);
            h.1 = h.1.saturating_add(tokens);
        }
    }

    let daily = by_day
        .into_iter()
        .map(|(day, (cost_usd, total_tokens))| {
            let mut by_provider = BTreeMap::new();
            by_provider.insert(
                provider,
                PeriodProviderValue {
                    cost_usd,
                    total_tokens,
                },
            );
            DailyTotals {
                day: day.to_string(),
                cost_usd,
                total_tokens,
                by_provider,
            }
        })
        .collect();

    let hourly = by_hour
        .into_iter()
        .map(|(hour_start_ms, (cost_usd, total_tokens))| {
            let mut by_provider = BTreeMap::new();
            by_provider.insert(
                provider,
                PeriodProviderValue {
                    cost_usd,
                    total_tokens,
                },
            );
            HourlyTotals {
                hour_start_ms,
                cost_usd,
                total_tokens,
                by_provider,
            }
        })
        .collect();

    ModelDetailUsage {
        daily,
        hourly,
        category_cost,
        speed_cost,
    }
}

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
    let model_usage =
        summarize_model_buckets(buckets, model.provider, &model.model, selected_projects);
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
            .child(text(value).font(tnum(21.0, 600.0, 26.0)).color(theme.text))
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
    let chart_periods = ChartPeriods::from_window(
        window,
        periods,
        hours,
        &model_usage.daily,
        &model_usage.hourly,
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::aggregate::merge_buckets;
    use crate::usage::types::UsageTokenTotals;

    #[test]
    fn summarize_model_buckets_matches_merge_buckets_for_selected_model() {
        let mk = |day: &str, hour: Option<i64>, model: &str, proj: Option<&str>, cost: f64| {
            UsageBucket {
                day: day.to_string(),
                hour_start_ms: hour,
                provider: UsageProviderKind::Claude,
                model: model.to_string(),
                project: proj.map(str::to_string),
                totals: UsageTokenTotals {
                    uncached_input_tokens: 1_000,
                    cached_input_tokens: 2_000,
                    cache_creation_tokens: 0,
                    output_tokens: 500,
                    reasoning_tokens: 0,
                },
                cost_usd: cost,
                cache_savings_usd: 0.25,
                category_cost: CategoryCost {
                    input: cost * 0.4,
                    cache_read: cost * 0.1,
                    cache_write: 0.0,
                    output: cost * 0.5,
                    unsplit: 0.0,
                },
                speed_cost: SpeedCost {
                    standard: cost,
                    fast: 0.0,
                    ultrafast: 0.0,
                    premium: 0.0,
                },
                records: 1,
                unpriced_records: 0,
                unpriced_tokens: 0,
                provider_reported_records: 0,
                sessions: vec!["s1".to_string()],
            }
        };

        let buckets = vec![
            mk("2026-11-20", Some(1000), "claude-opus-5-5", Some("/a"), 2.0),
            mk("2026-11-20", Some(1000), "claude-opus-5-5", Some("/b"), 3.0),
            mk("2026-11-20", Some(1000), "other-model", Some("/a"), 9.0),
        ];
        let selected = BTreeSet::from(["/a".to_string()]);
        let summary = summarize_model_buckets(
            &buckets,
            UsageProviderKind::Claude,
            "claude-opus-5-5",
            &selected,
        );
        let merged = merge_buckets(&buckets, &BTreeSet::new(), |b| {
            b.provider == UsageProviderKind::Claude
                && b.model == "claude-opus-5-5"
                && selected.contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY))
        });

        assert_eq!(summary.daily.len(), merged.daily.len());
        assert_eq!(summary.daily[0].total_tokens, merged.daily[0].total_tokens);
        assert!((summary.daily[0].cost_usd - merged.daily[0].cost_usd).abs() < 1e-9);
        assert_eq!(summary.hourly.len(), merged.hourly.len());
        assert!((summary.category_cost.output - merged.category_cost.output).abs() < 1e-9);
        assert!((summary.speed_cost.standard - merged.speed_cost.standard).abs() < 1e-9);
    }
}
