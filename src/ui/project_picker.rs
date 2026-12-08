use std::collections::BTreeSet;
use std::path::Path;

use rune::{
    Align, Color, El, Image, Key, ScrollSpec, Shadow, Side, TextEdit, col, el, icon, row, text,
};
use rune_kit::TextInput;

use crate::usage::format::{format_tokens, format_usd};
use crate::usage::types::{ProjectTotals, UNASSIGNED_PROJECT_KEY, UsageMetric};

use super::icons::{CHECK_ICON, CLOSE_ICON, SEARCH_ICON};
use super::theme::{UsageTheme, num_font, ui_font};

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

fn checkmark_ink(bg: Color) -> Color {
    super::theme::accessible_ink_on(bg)
}

#[allow(clippy::too_many_arguments)]
pub fn build_project_picker<S: 'static>(
    picker: &ProjectPickerState,
    all_projects: &[ProjectTotals],
    selected_projects: &BTreeSet<String>,
    metric: UsageMetric,
    anchor_key: &str,
    viewport_size: (f32, f32),
    _antigravity_img: Option<&Image>,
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

    let query = picker.search.text.trim();
    let filtered: Vec<&ProjectTotals> = sorted
        .iter()
        .copied()
        .filter(|p| project_matches_query(p, query))
        .collect();

    let close_esc = on_close.clone();
    let mut search_input_builder = TextInput::new(&picker.search)
        .placeholder("Search projects")
        .label("Search projects")
        .leading_icon(&SEARCH_ICON)
        .leading_icon_size(14.0)
        .plain()
        .width(None)
        .height(32.0)
        .text_style(ui_font(13.0, 400.0, 18.0))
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
                .role("button")
                .label("Clear search")
                .focusable(true)
                .size(20.0, 20.0)
                .center()
                .radius(4.0)
                .hover(theme.row_hover)
                .on_press(move |s: &mut S| {
                    get_picker(s).search = TextEdit::new("");
                })
                .child(icon(&CLOSE_ICON, 12.0).color(theme.text_muted)),
        );
    }

    let search_input = search_input_builder
        .build(&theme.kit)
        .key("project-picker-search-input")
        .autofocus();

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
                theme.accent
            } else {
                theme.control_border
            },
        )
        .child(el().grow(1.0).shrink().min_w(0.0).child(search_input));

    let search_header = col()
        .key("project-picker-header")
        .w_full()
        .px(12.0)
        .pt(12.0)
        .pb(8.0)
        .child(search_box);

    let summary_el = if selected_projects.is_empty() {
        text(format!("Showing all {} projects", all_projects.len()))
            .font(ui_font(12.0, 400.0, 16.0))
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
            .child(
                text(format!("{} selected", selected_projects.len()))
                    .font(ui_font(12.0, 500.0, 16.0))
                    .color(theme.text),
            )
            .child(
                text("·")
                    .font(ui_font(12.0, 400.0, 16.0))
                    .color(theme.text_muted),
            )
            .child(
                text(sum_str)
                    .font(num_font(12.0, 400.0, 16.0))
                    .color(theme.text_muted)
                    .truncate(),
            )
    };

    let mut action_pills = row().center_y().gap(8.0);
    if !query.is_empty() && !filtered.is_empty() {
        let match_count = filtered.len();
        let matching_keys: Vec<String> = filtered.iter().map(|p| p.project_key.clone()).collect();
        let all_matched_selected = matching_keys.iter().all(|k| selected_projects.contains(k));
        action_pills = action_pills.child(
            row()
                .key("project-picker-select-matches")
                .role("button")
                .label(format!("Include {match_count} matching projects"))
                .focusable(true)
                .h(24.0)
                .px(8.0)
                .center()
                .radius(6.0)
                .fill(theme.seg_track)
                .border(1.0, theme.border)
                .hover(theme.row_hover)
                .on_press(move |s: &mut S| on_select_many(s, matching_keys.clone()))
                .child(
                    text(format!("Include {match_count}"))
                        .font(ui_font(12.0, 500.0, 16.0))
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
                .role("button")
                .label("Show all projects")
                .focusable(true)
                .h(24.0)
                .px(8.0)
                .center()
                .radius(6.0)
                .fill(theme.seg_track)
                .border(1.0, theme.border)
                .hover(theme.row_hover)
                .on_press(move |s: &mut S| on_clear(s))
                .child(
                    text("Show all")
                        .font(ui_font(12.0, 500.0, 16.0))
                        .color(theme.text),
                ),
        );
    }

    let action_strip = row()
        .key("project-picker-actions")
        .w_full()
        .px(12.0)
        .py(8.0)
        .justify_between()
        .center_y()
        .gap(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border_subtle)
        .child(el().grow(1.0).shrink().min_w(0.0).child(summary_el))
        .child(action_pills);

    let mut name_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for p in &filtered {
        *name_counts.entry(p.display_name.as_str()).or_insert(0) += 1;
    }

    let show_only_col = all_projects.len() > 1;
    let mut rows_col = col().w_full().padding(8.0).gap(2.0);
    if all_projects.is_empty() {
        rows_col = rows_col.child(
            row().w_full().py(24.0).center().child(
                text("No projects in this time range")
                    .font(ui_font(13.0, 400.0, 18.0))
                    .color(theme.text_muted),
            ),
        );
    } else if filtered.is_empty() {
        rows_col = rows_col.child(
            row().w_full().py(24.0).px(12.0).center().child(
                text(format!("No projects matching \"{query}\""))
                    .font(ui_font(13.0, 400.0, 18.0))
                    .color(theme.text_muted)
                    .truncate(),
            ),
        );
    } else {
        for proj in &filtered {
            let is_selected = selected_projects.contains(&proj.project_key);
            let is_solo_selected = is_selected && selected_projects.len() == 1;
            let has_name_collision = name_counts
                .get(proj.display_name.as_str())
                .copied()
                .unwrap_or(0)
                > 1;
            let a11y_label = if has_name_collision
                && let Some(ref path) = proj.display_path
            {
                format!("{} ({path})", proj.display_name)
            } else {
                proj.display_name.clone()
            };

            let checkbox = if is_selected {
                el().size(16.0, 16.0)
                    .radius(4.0)
                    .center()
                    .fill(theme.accent)
                    .child(icon(&CHECK_ICON, 12.0).color(checkmark_ink(theme.accent)))
            } else {
                el().size(16.0, 16.0)
                    .radius(4.0)
                    .fill(Color::TRANSPARENT)
                    .border(1.5, theme.control_border)
            };

            let mut info_col = col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(proj.display_name.clone())
                        .font(ui_font(13.0, 500.0, 18.0))
                        .color(theme.text)
                        .truncate(),
                );

            if let Some(ref path) = proj.display_path {
                info_col = info_col.child(
                    text(path.clone())
                        .font(ui_font(12.0, 400.0, 16.0))
                        .color(theme.text_faint)
                        .truncate(),
                );
            }

            let badge_text = match metric {
                UsageMetric::Tokens => format_tokens(proj.total_tokens),
                UsageMetric::Cost => format_usd(proj.cost_usd),
            };

            let toggle_fn = on_toggle.clone();
            let pk_toggle = proj.project_key.clone();
            let checkbox_btn = row()
                .key(format!("project-check-{}", proj.project_key))
                .role("checkbox")
                .label(a11y_label.clone())
                .checked(is_selected)
                .focusable(true)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .py(8.0)
                .pl(8.0)
                .pr(if show_only_col { 8.0 } else { 10.0 })
                .gap(12.0)
                .center_y()
                .radius(6.0)
                .on_press(move |s: &mut S| toggle_fn(s, pk_toggle.clone()))
                .child(checkbox)
                .child(info_col)
                .child(
                    text(badge_text)
                        .font(num_font(12.0, 500.0, 16.0))
                        .color(if is_selected {
                            theme.text
                        } else {
                            theme.text_muted
                        }),
                );

            let mut item_row = row()
                .key(format!("project-row-{}", proj.project_key))
                .w_full()
                .pr(if show_only_col { 6.0 } else { 0.0 })
                .center_y()
                .radius(8.0)
                .hover(theme.row_hover)
                .child(checkbox_btn);

            if show_only_col {
                if !is_solo_selected {
                    let solo_fn = on_solo.clone();
                    let pk_solo = proj.project_key.clone();
                    let only_btn = row()
                        .key(format!("project-only-{}", proj.project_key))
                        .role("button")
                        .label(format!("Show only {a11y_label}"))
                        .focusable(true)
                        .w(40.0)
                        .h(24.0)
                        .center()
                        .radius(6.0)
                        .hover(theme.seg_active)
                        .on_press(move |s: &mut S| solo_fn(s, pk_solo.clone()))
                        .child(
                            text("Only")
                                .font(ui_font(11.0, 500.0, 14.0))
                                .color(theme.text_faint),
                        );
                    item_row = item_row.child(only_btn);
                } else {
                    item_row = item_row.child(el().w(40.0));
                }
            }

            if is_selected {
                item_row = item_row.fill(theme.row_selected);
            }

            rows_col = rows_col.child(item_row);
        }
    }

    let (win_w, win_h) = viewport_size;
    let picker_w = 368.0_f32.min((win_w - 24.0).max(260.0));
    let list_max_h = (win_h - 180.0).clamp(110.0, 360.0);

    let scroll_viewport = col()
        .key("project-picker-scroll")
        .w_full()
        .max_h(list_max_h)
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

    let close_modal = on_close;
    let mut popover_card = col()
        .key("project-picker-popover")
        .role("dialog")
        .label("Filter by project")
        .modal(true, move |s: &mut S| close_modal(s))
        .focus_return(anchor_key)
        .w(picker_w)
        .min_h(0.0)
        .radius(12.0)
        .continuous_corners()
        .fill(theme.surface)
        .border(1.0, theme.border)
        .on_background_press(|_: &mut S| {})
        .anchored_fit(anchor_key, Side::Bottom, Align::Start, 8.0)
        .anchored_round()
        .child(search_header)
        .child(action_strip)
        .child(list_area);

    if !theme.is_dark {
        popover_card = popover_card.box_shadow(Shadow {
            y: 8.0,
            blur: 24.0,
            color: Color::BLACK.alpha(0.08),
            ..Default::default()
        });
    }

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

        assert!(project_matches_query(&re_wave, "labs"));
        assert!(project_matches_query(&billing, "~/WORK/billing"));
        assert!(!project_matches_query(&wave, "labs"));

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
}
