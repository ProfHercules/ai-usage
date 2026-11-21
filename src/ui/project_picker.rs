use std::collections::BTreeSet;
use std::path::Path;

use rune::{
    Align, Color, El, Image, Key, ScrollSpec, Shadow, Side, TextEdit, col, el, icon, row, text,
};
use rune_kit::TextInput;

use crate::usage::format::{format_tokens, format_usd};
use crate::usage::types::{ProjectTotals, UNASSIGNED_PROJECT_KEY, UsageMetric};

use super::icons::{CHECK_ICON, CLOSE_ICON, SEARCH_ICON, provider_icon_el};
use super::theme::{UsageTheme, tnum};

#[derive(Default)]
pub struct ProjectPickerState {
    pub open: bool,
    pub search: TextEdit,
}

impl ProjectPickerState {
    pub fn open(&mut self) {
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.search = TextEdit::new("");
    }

    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open();
        }
    }
}

/// Returns whether a project matches a user's search query (case-insensitive against
/// `display_name` or `display_path`, supporting multi-term queries too).
pub fn project_matches_query(project: &ProjectTotals, query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return true;
    }
    let q = trimmed.to_ascii_lowercase();
    let name_lower = project.display_name.to_ascii_lowercase();
    let path_lower = project
        .display_path
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    if name_lower.contains(&q) || path_lower.contains(&q) {
        return true;
    }

    // Multi-word queries match if every whitespace-separated term appears in name or path.
    let mut terms = q.split_whitespace();
    let first = terms.next();
    let second = terms.next();
    if second.is_none() {
        return false;
    }
    first
        .into_iter()
        .chain(second)
        .chain(terms)
        .all(|term| name_lower.contains(term) || path_lower.contains(term))
}

fn resolve_project_label(key: &str, all_projects: &[ProjectTotals]) -> String {
    if let Some(proj) = all_projects.iter().find(|p| p.project_key == key) {
        return proj.display_name.clone();
    }
    if key == UNASSIGNED_PROJECT_KEY {
        return "Unassigned".to_string();
    }
    Path::new(key)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(key)
        .to_string()
}

/// Formats the header breadcrumb trigger label for the current multi-project selection:
/// - empty -> `"All projects"`
/// - 1 selected -> `"wave-rewrite"`
/// - K selected -> `"wave-rewrite +2"` (leading with the highest-ranked visible project)
pub fn project_breadcrumb_label(
    selected: &BTreeSet<String>,
    all_projects: &[ProjectTotals],
) -> String {
    match selected.len() {
        0 => "All projects".to_string(),
        1 => {
            let key = selected.iter().next().map(String::as_str).unwrap_or("");
            resolve_project_label(key, all_projects)
        }
        count => {
            let primary = all_projects
                .iter()
                .find(|p| selected.contains(&p.project_key))
                .map(|p| p.display_name.clone())
                .unwrap_or_else(|| {
                    let first = selected.iter().next().map(String::as_str).unwrap_or("");
                    resolve_project_label(first, all_projects)
                });
            format!("{primary} +{}", count - 1)
        }
    }
}

/// Compact USD formatter for narrow checklist badges (`$10.7K`, `$1.2M`, `$842.50`).
fn format_compact_usd(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "$0.00".to_string();
    }
    if value >= 999_500.0 {
        let scaled = value / 1_000_000.0;
        let s = if scaled >= 100.0 {
            format!("{scaled:.0}")
        } else if scaled >= 10.0 {
            format!("{scaled:.1}")
        } else {
            format!("{scaled:.2}")
        };
        let trimmed = if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.')
        } else {
            s.as_str()
        };
        format!("${trimmed}M")
    } else if value >= 999.995 {
        let scaled = value / 1_000.0;
        let s = if scaled >= 100.0 {
            format!("{scaled:.0}")
        } else if scaled >= 10.0 {
            format!("{scaled:.1}")
        } else {
            format!("{scaled:.2}")
        };
        let trimmed = if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.')
        } else {
            s.as_str()
        };
        format!("${trimmed}K")
    } else {
        format_usd(value)
    }
}

fn checkmark_ink(bg: Color) -> Color {
    let luma = 0.299 * bg.r + 0.587 * bg.g + 0.114 * bg.b;
    if luma > 0.65 {
        Color::BLACK
    } else {
        Color::WHITE
    }
}

/// Builds the floating multi-select Project Picker popover and pushes its click-outside
/// backdrop + anchored frosted-glass card into `layer`.
#[allow(clippy::too_many_arguments)]
pub fn build_project_picker<S: 'static>(
    picker: &ProjectPickerState,
    all_projects: &[ProjectTotals],
    selected_projects: &BTreeSet<String>,
    metric: UsageMetric,
    anchor_key: &str,
    antigravity_img: Option<&Image>,
    theme: &UsageTheme,
    layer: &mut Vec<El>,
    get_picker: fn(&mut S) -> &mut ProjectPickerState,
    on_close: impl Fn(&mut S) + Clone + 'static,
    on_toggle: impl Fn(&mut S, String) + Clone + 'static,
    on_solo: impl Fn(&mut S, String) + Clone + 'static,
    on_select_many: impl Fn(&mut S, Vec<String>) + 'static,
    on_clear: impl Fn(&mut S) + 'static,
) {
    if !picker.open {
        return;
    }

    // 1. Full-window transparent click-outside backdrop
    let close_backdrop = on_close.clone();
    layer.push(
        el().key("project-picker-backdrop")
            .role("none")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .on_background_press(move |s: &mut S| close_backdrop(s)),
    );

    // 2. Sort all projects by active metric descending (no 18-item cap)
    let mut sorted: Vec<&ProjectTotals> = all_projects.iter().collect();
    sorted.sort_by(|a, b| match metric {
        UsageMetric::Tokens => b
            .total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| b.cost_usd.total_cmp(&a.cost_usd))
            .then_with(|| a.display_name.cmp(&b.display_name))
            .then_with(|| a.project_key.cmp(&b.project_key)),
        UsageMetric::Cost => b
            .cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.total_tokens.cmp(&a.total_tokens))
            .then_with(|| a.display_name.cmp(&b.display_name))
            .then_with(|| a.project_key.cmp(&b.project_key)),
    });

    let max_metric_val = sorted
        .first()
        .map(|p| match metric {
            UsageMetric::Tokens => p.total_tokens as f64,
            UsageMetric::Cost => p.cost_usd,
        })
        .unwrap_or(0.0);

    let query = picker.search.text.trim();
    let filtered: Vec<&ProjectTotals> = sorted
        .iter()
        .copied()
        .filter(|p| project_matches_query(p, query))
        .collect();

    // 3. Header + Search bar
    let close_esc = on_close.clone();
    let mut search_input_builder = TextInput::new(&picker.search)
        .placeholder("Filter projects…")
        .label("Filter projects")
        .leading_icon(&SEARCH_ICON)
        .leading_icon_size(13.5)
        .plain()
        .width(None)
        .height(30.0)
        .text_style(tnum(12.5, 400.0, 16.0))
        .on_edit(move |s: &mut S| &mut get_picker(s).search)
        .on_key(move |s: &mut S, ev, _| {
            if ev.key == Key::Escape {
                close_esc(s);
                true
            } else {
                false
            }
        });

    if !picker.search.text.is_empty() {
        search_input_builder = search_input_builder.trailing(
            row()
                .key("project-picker-search-clear")
                .size(18.0, 18.0)
                .center()
                .radius(4.0)
                .hover(theme.row_hover)
                .on_press(move |s: &mut S| {
                    get_picker(s).search = TextEdit::new("");
                })
                .child(icon(&CLOSE_ICON, 10.5).color(theme.text_muted)),
        );
    }

    let search_input = search_input_builder
        .build(&theme.kit)
        .key("project-picker-search-input");

    let search_box = row()
        .key("project-picker-search")
        .w_full()
        .h(32.0)
        .center_y()
        .radius(8.0)
        .fill(theme.seg_track)
        .border(
            1.0,
            if picker.search.focused {
                theme.accent.alpha(0.65)
            } else {
                theme.border_subtle
            },
        )
        .child(el().grow(1.0).shrink().min_w(0.0).child(search_input));

    let search_header = col()
        .key("project-picker-header")
        .w_full()
        .px(10.0)
        .pt(10.0)
        .pb(8.0)
        .child(search_box);

    // 4. Smart Action Strip
    let summary_el = if selected_projects.is_empty() {
        text(format!("All projects ({})", all_projects.len()))
            .font(tnum(11.5, 500.0, 15.0))
            .color(theme.text_muted)
            .truncate()
    } else {
        let mut sel_tokens = 0u64;
        let mut sel_cost = 0.0f64;
        for p in all_projects {
            if selected_projects.contains(&p.project_key) {
                sel_tokens = sel_tokens.saturating_add(p.total_tokens);
                sel_cost += p.cost_usd;
            }
        }
        let sum_str = match metric {
            UsageMetric::Tokens => format_tokens(sel_tokens),
            UsageMetric::Cost => format_usd(sel_cost),
        };
        row()
            .center_y()
            .gap(6.0)
            .shrink()
            .min_w(0.0)
            .child(el().size(6.0, 6.0).radius(3.0).fill(theme.accent))
            .child(
                text(format!("{} selected · {sum_str}", selected_projects.len()))
                    .font(tnum(11.5, 500.0, 15.0))
                    .color(theme.text)
                    .truncate(),
            )
    };

    let mut action_pills = row().center_y().gap(6.0);
    if !query.is_empty() && !filtered.is_empty() {
        let match_count = filtered.len();
        let matching_keys: Vec<String> = filtered.iter().map(|p| p.project_key.clone()).collect();
        let all_matched_selected = matching_keys.iter().all(|k| selected_projects.contains(k));
        action_pills = action_pills.child(
            row()
                .key("project-picker-select-matches")
                .h(21.0)
                .px(8.0)
                .center()
                .radius(6.0)
                .fill(
                    theme
                        .accent
                        .alpha(if all_matched_selected { 0.09 } else { 0.18 }),
                )
                .border(
                    1.0,
                    theme
                        .accent
                        .alpha(if all_matched_selected { 0.22 } else { 0.45 }),
                )
                .hover(theme.accent.alpha(0.28))
                .on_press(move |s: &mut S| on_select_many(s, matching_keys.clone()))
                .child(
                    text(format!("Select {match_count}"))
                        .font(tnum(11.0, 500.0, 13.0))
                        .color(if all_matched_selected {
                            theme.text_muted
                        } else {
                            theme.text
                        }),
                ),
        );
    }

    if !selected_projects.is_empty() {
        action_pills = action_pills.child(
            row()
                .key("project-picker-clear")
                .h(21.0)
                .px(8.0)
                .center()
                .radius(6.0)
                .fill(theme.seg_track)
                .border(1.0, theme.border_subtle)
                .hover(theme.row_hover)
                .on_press(move |s: &mut S| on_clear(s))
                .child(
                    text("Clear")
                        .font(tnum(11.0, 500.0, 13.0))
                        .color(theme.text_muted),
                ),
        );
    }

    let action_strip = row()
        .key("project-picker-actions")
        .w_full()
        .px(12.0)
        .py(7.0)
        .justify_between()
        .center_y()
        .gap(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border_subtle)
        .child(el().grow(1.0).shrink().min_w(0.0).child(summary_el))
        .child(action_pills);

    // 5. Scrollable Checklist (all matching projects, no 18-item cap)
    let mut rows_col = col().w_full().padding(6.0).gap(2.0);
    if all_projects.is_empty() {
        rows_col = rows_col.child(
            row().w_full().py(28.0).center().child(
                text("No projects in this time range")
                    .font(tnum(12.0, 400.0, 16.0))
                    .color(theme.text_muted),
            ),
        );
    } else if filtered.is_empty() {
        rows_col = rows_col.child(
            row().w_full().py(28.0).px(12.0).center().child(
                text(format!("No projects matching \"{query}\""))
                    .font(tnum(12.0, 400.0, 16.0))
                    .color(theme.text_muted)
                    .truncate(),
            ),
        );
    } else {
        for proj in &filtered {
            let is_selected = selected_projects.contains(&proj.project_key);
            let is_solo_selected = is_selected && selected_projects.len() == 1;
            let dom_color = proj
                .providers
                .first()
                .map(|&p| theme.provider_color(p))
                .unwrap_or(theme.accent);
            let metric_val = match metric {
                UsageMetric::Tokens => proj.total_tokens as f64,
                UsageMetric::Cost => proj.cost_usd,
            };
            let spark_frac = if max_metric_val > 0.0 && metric_val > 0.0 {
                (metric_val / max_metric_val).clamp(0.03, 1.0) as f32
            } else {
                0.0
            };

            let checkbox = if is_selected {
                el().size(15.0, 15.0)
                    .radius(4.0)
                    .center()
                    .fill(dom_color)
                    .child(icon(&CHECK_ICON, 10.5).color(checkmark_ink(dom_color)))
            } else {
                el().size(15.0, 15.0)
                    .radius(4.0)
                    .fill(Color::TRANSPARENT)
                    .border(1.25, theme.border)
            };

            let mut title_row = row().w_full().center_y().gap(5.0).child(
                text(proj.display_name.clone())
                    .font(tnum(12.5, if is_selected { 600.0 } else { 500.0 }, 16.0))
                    .color(theme.text)
                    .truncate()
                    .shrink(),
            );
            for &prov in proj.providers.iter().take(2) {
                title_row = title_row.child(provider_icon_el(
                    prov,
                    11.0,
                    theme.text_muted,
                    antigravity_img,
                ));
            }

            let mut info_col = col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(3.0)
                .child(title_row);

            if let Some(ref path) = proj.display_path {
                info_col = info_col.child(
                    text(path.clone())
                        .font(tnum(10.5, 400.0, 13.0))
                        .color(theme.text_faint)
                        .truncate(),
                );
            }

            let mut spark_track = el().w_full().h(2.0).radius(1.0).fill(theme.border_subtle);
            if spark_frac > 0.0 {
                spark_track = spark_track.child(
                    el().w_frac(spark_frac)
                        .h(2.0)
                        .radius(1.0)
                        .fill(dom_color.alpha(if is_selected { 0.95 } else { 0.72 })),
                );
            }
            info_col = info_col.child(spark_track);

            let badge_text = match metric {
                UsageMetric::Tokens => format_tokens(proj.total_tokens),
                UsageMetric::Cost => format_compact_usd(proj.cost_usd),
            };

            let solo_fn = on_solo.clone();
            let pk_solo = proj.project_key.clone();
            let only_btn = row()
                .key(format!("project-only-{}", proj.project_key))
                .h(20.0)
                .px(6.0)
                .center()
                .radius(5.0)
                .fill(theme.seg_track)
                .border(1.0, theme.border_subtle)
                .hover(theme.seg_active)
                .hover_alone()
                .group_opacity(if is_solo_selected { 0.45 } else { 0.72 }, 1.0)
                .on_press(move |s: &mut S| solo_fn(s, pk_solo.clone()))
                .child(
                    text("Only")
                        .font(tnum(10.5, 500.0, 12.0))
                        .color(theme.text_muted),
                );

            let right_group = row()
                .center_y()
                .gap(6.0)
                .child(
                    text(badge_text)
                        .font(tnum(11.5, 500.0, 15.0))
                        .color(if is_selected {
                            theme.text
                        } else {
                            theme.text_muted
                        }),
                )
                .child(only_btn);

            let toggle_fn = on_toggle.clone();
            let pk_toggle = proj.project_key.clone();
            let mut item_row = row()
                .key(format!("project-row-{}", proj.project_key))
                .w_full()
                .px(8.0)
                .py(7.0)
                .gap(9.0)
                .center_y()
                .radius(8.0)
                .hover_group()
                .hover(theme.row_hover)
                .on_press(move |s: &mut S| toggle_fn(s, pk_toggle.clone()))
                .child(checkbox)
                .child(info_col)
                .child(right_group);

            if is_selected {
                item_row = item_row
                    .fill(dom_color.alpha(if theme.is_dark { 0.12 } else { 0.09 }))
                    .border(
                        1.0,
                        dom_color.alpha(if theme.is_dark { 0.26 } else { 0.22 }),
                    );
            }

            rows_col = rows_col.child(item_row);
        }
    }

    let scroll_viewport = col()
        .key("project-picker-scroll")
        .w_full()
        .max_h(360.0)
        .min_h(0.0)
        .shrink()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(12.0)
        .child(rows_col);

    let list_area = theme
        .kit
        .scroll_bar(scroll_viewport)
        .w_full()
        .shrink()
        .min_h(0.0);

    // 6. Floating frosted-glass popover card anchored crisply below `anchor_key`
    let popover_card = col()
        .key("project-picker-popover")
        .role("dialog")
        .label("Filter by project")
        .w(372.0)
        .min_h(0.0)
        .radius(12.0)
        .continuous_corners()
        .backdrop_blur(14.0)
        .fill(theme.surface_tooltip)
        .border(1.0, theme.border)
        .box_shadow(Shadow {
            y: 12.0,
            blur: 32.0,
            spread: -4.0,
            color: Color::BLACK.alpha(if theme.is_dark { 0.48 } else { 0.16 }),
            ..Default::default()
        })
        .box_shadow(Shadow {
            y: 2.0,
            blur: 8.0,
            color: Color::BLACK.alpha(if theme.is_dark { 0.28 } else { 0.08 }),
            ..Default::default()
        })
        .on_background_press(|_: &mut S| {})
        .anchored_fit(anchor_key, Side::Bottom, Align::Start, 6.0)
        .anchored_round()
        .child(search_header)
        .child(action_strip)
        .child(list_area);

    layer.push(popover_card);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::types::{UsageProviderKind, UsageTokenTotals};

    fn make_project(
        key: &str,
        name: &str,
        path: Option<&str>,
        tokens: u64,
        cost: f64,
    ) -> ProjectTotals {
        ProjectTotals {
            project_key: key.to_string(),
            display_name: name.to_string(),
            display_path: path.map(str::to_string),
            providers: vec![UsageProviderKind::Claude],
            cost_usd: cost,
            total_tokens: tokens,
            tokens: UsageTokenTotals::default(),
            records: 1,
            sessions: 1,
            cost_share: 0.0,
            token_share: 0.0,
        }
    }

    #[test]
    fn breadcrumb_label_covers_empty_single_and_multi_selection() {
        let projects = vec![
            make_project(
                "/dev/wave-rewrite",
                "wave-rewrite",
                Some("~/dev/wave-rewrite"),
                5_000,
                120.0,
            ),
            make_project("/dev/wave", "wave", Some("~/dev/wave"), 3_000, 80.0),
            make_project(
                "/dev/re-wave",
                "re-wave",
                Some("~/dev/re-wave"),
                1_000,
                20.0,
            ),
        ];

        let empty = BTreeSet::new();
        assert_eq!(project_breadcrumb_label(&empty, &projects), "All projects");

        let single: BTreeSet<String> = ["/dev/wave-rewrite".to_string()].into_iter().collect();
        assert_eq!(project_breadcrumb_label(&single, &projects), "wave-rewrite");

        let multi: BTreeSet<String> = [
            "/dev/wave-rewrite".to_string(),
            "/dev/wave".to_string(),
            "/dev/re-wave".to_string(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            project_breadcrumb_label(&multi, &projects),
            "wave-rewrite +2"
        );

        // Fallback when selected project isn't in current window's `all_projects`
        let unassigned: BTreeSet<String> =
            [UNASSIGNED_PROJECT_KEY.to_string()].into_iter().collect();
        assert_eq!(
            project_breadcrumb_label(&unassigned, &projects),
            "Unassigned"
        );

        let missing: BTreeSet<String> = ["/Users/alice/work/legacy-app".to_string()]
            .into_iter()
            .collect();
        assert_eq!(project_breadcrumb_label(&missing, &projects), "legacy-app");
    }

    #[test]
    fn search_matching_checks_name_and_path_case_insensitively() {
        let wave_rewrite = make_project(
            "/Users/alice/dev/wave-rewrite",
            "wave-rewrite",
            Some("~/dev/wave-rewrite"),
            5_000,
            100.0,
        );
        let wave = make_project(
            "/Users/alice/dev/wave",
            "wave",
            Some("~/dev/wave"),
            3_000,
            60.0,
        );
        let re_wave = make_project(
            "/Users/alice/labs/re-wave",
            "re-wave",
            Some("~/labs/re-wave"),
            1_000,
            20.0,
        );
        let billing = make_project(
            "/Users/alice/work/billing-engine",
            "billing-engine",
            Some("~/work/billing-engine"),
            2_000,
            40.0,
        );

        assert!(project_matches_query(&wave_rewrite, ""));
        assert!(project_matches_query(&wave_rewrite, "   "));
        assert!(project_matches_query(&wave_rewrite, "WAVE"));
        assert!(project_matches_query(&wave, "wave"));
        assert!(project_matches_query(&re_wave, "WaVe"));
        assert!(!project_matches_query(&billing, "wave"));

        // Matches against display_path
        assert!(project_matches_query(&re_wave, "labs"));
        assert!(project_matches_query(&billing, "~/WORK/billing"));
        assert!(!project_matches_query(&wave, "labs"));

        // Multi-term query across path and name
        assert!(project_matches_query(&re_wave, "labs wave"));
        assert!(!project_matches_query(&wave, "labs wave"));
    }

    #[test]
    fn picker_state_open_and_close_clears_search() {
        let mut picker = ProjectPickerState::default();
        assert!(!picker.open);
        picker.open();
        assert!(picker.open);
        picker.search = TextEdit::new("wave");
        picker.close();
        assert!(!picker.open);
        assert!(picker.search.text.is_empty());
    }

    #[test]
    fn compact_usd_formats_cleanly() {
        assert_eq!(format_compact_usd(0.0), "$0.00");
        assert_eq!(format_compact_usd(42.5), "$42.50");
        assert_eq!(format_compact_usd(999.99), "$999.99");
        assert_eq!(format_compact_usd(999.995), "$1K");
        assert_eq!(format_compact_usd(999.999), "$1K");
        assert_eq!(format_compact_usd(1_250.0), "$1.25K");
        assert_eq!(format_compact_usd(10_700.0), "$10.7K");
        assert_eq!(format_compact_usd(100_000.0), "$100K");
        assert_eq!(format_compact_usd(120_000.0), "$120K");
        assert_eq!(format_compact_usd(999_499.0), "$999K");
        assert_eq!(format_compact_usd(999_500.0), "$1M");
        assert_eq!(format_compact_usd(999_999.0), "$1M");
        assert_eq!(format_compact_usd(1_500_000.0), "$1.5M");
        assert_eq!(format_compact_usd(100_000_000.0), "$100M");
    }
}
