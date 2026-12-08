use chrono::{Datelike, Duration, NaiveDate};
use rune::{El, Key, ScrollSpec, TextEdit, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, TextInput};

use crate::usage::format::{local_today, parse_ymd};

use super::UsageApp;
use super::theme::{UsageTheme, num_font, ui_font};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomRangeErrorField {
    Since,
    Until,
    Both,
}

#[derive(Default)]
pub struct CustomRangeForm {
    pub open: bool,
    pub since: TextEdit,
    pub until: TextEdit,
    pub error: Option<(CustomRangeErrorField, String)>,
}

impl CustomRangeForm {
    pub fn open_with(&mut self, since_day: &str, until_day: &str) {
        self.open = true;
        self.error = None;
        self.since = TextEdit::new(since_day);
        self.until = TextEdit::new(until_day);
    }

    pub fn parse_dates(&self) -> Result<(String, String), (CustomRangeErrorField, String)> {
        let Some(since) = parse_ymd(&self.since.text) else {
            return Err((
                CustomRangeErrorField::Since,
                "Enter start date as YYYY-MM-DD".to_string(),
            ));
        };
        let Some(until) = parse_ymd(&self.until.text) else {
            return Err((
                CustomRangeErrorField::Until,
                "Enter end date as YYYY-MM-DD".to_string(),
            ));
        };
        if !(2000..=2100).contains(&since.year()) {
            return Err((
                CustomRangeErrorField::Since,
                "Dates must be between 2000-01-01 and 2100-12-31".to_string(),
            ));
        }
        if !(2000..=2100).contains(&until.year()) {
            return Err((
                CustomRangeErrorField::Until,
                "Dates must be between 2000-01-01 and 2100-12-31".to_string(),
            ));
        }
        if since > until {
            return Err((
                CustomRangeErrorField::Both,
                "Start date must be on or before end date".to_string(),
            ));
        }
        Ok((
            since.format("%Y-%m-%d").to_string(),
            until.format("%Y-%m-%d").to_string(),
        ))
    }
}

/// Adjusts a valid YYYY-MM-DD draft by `delta_days`. Invalid or partial drafts are preserved
/// unchanged so typing is never overwritten.
fn step_date_edit(edit: &mut TextEdit, delta_days: i64) -> bool {
    let Some(base) = parse_ymd(&edit.text) else {
        return false;
    };
    let next = base + Duration::days(delta_days);
    if (2000..=2100).contains(&next.year()) {
        *edit = TextEdit::new(next.format("%Y-%m-%d").to_string());
    }
    true
}

fn calendar_presets(now_ms: i64) -> [(&'static str, String, String); 3] {
    let today = local_today(now_ms);
    let fmt = |d: NaiveDate| d.format("%Y-%m-%d").to_string();

    let this_month_start = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
    let prev_month_end = this_month_start - Duration::days(1);
    let prev_month_start =
        NaiveDate::from_ymd_opt(prev_month_end.year(), prev_month_end.month(), 1)
            .unwrap_or(prev_month_end);
    let ytd_start = NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap_or(today);

    [
        ("This month", fmt(this_month_start), fmt(today)),
        ("Last month", fmt(prev_month_start), fmt(prev_month_end)),
        ("Year to date", fmt(ytd_start), fmt(today)),
    ]
}

pub fn build_custom_range_dialog(
    state: &UsageApp,
    viewport_size: (f32, f32),
    theme: &UsageTheme,
    layer: &mut Vec<El>,
) {
    let form = &state.custom_range_form;
    if !form.open {
        return;
    }

    let (win_w, win_h) = viewport_size;
    let dialog_w = 440.0_f32.min((win_w - 32.0).max(320.0));
    let scroll_max_h = (win_h - if form.error.is_some() { 196.0 } else { 172.0 }).clamp(96.0, 400.0);

    let now_ms = state.reference_now_ms();
    let [p0, p1, p2] = calendar_presets(now_ms);
    let make_chip = |label: &'static str, since: String, until: String| {
        row()
            .key(format!("preset-chip-{label}"))
            .role("button")
            .label(label)
            .focusable(true)
            .h(32.0)
            .px(12.0)
            .radius(5.0)
            .center()
            .fill(theme.seg_track)
            .border(1.0, theme.border)
            .hover(theme.seg_active)
            .on_press(move |s: &mut UsageApp| {
                s.custom_range_form.since = TextEdit::new(&since);
                s.custom_range_form.until = TextEdit::new(&until);
                s.custom_range_form.error = None;
            })
            .child(
                text(label)
                    .font(ui_font(12.0, 500.0, 16.0))
                    .color(theme.text),
            )
    };

    let chips_section = col()
        .w_full()
        .gap(8.0)
        .child(
            text("Calendar shortcuts")
                .font(ui_font(12.0, 500.0, 16.0))
                .color(theme.text_muted),
        )
        .child(
            row()
                .w_full()
                .gap(8.0)
                .child(make_chip(p0.0, p0.1, p0.2))
                .child(make_chip(p1.0, p1.1, p1.2))
                .child(make_chip(p2.0, p2.1, p2.2)),
        );

    let field_label_row = |label: &str| {
        row()
            .w_full()
            .justify_between()
            .center_y()
            .child(
                text(label)
                    .font(ui_font(12.0, 500.0, 16.0))
                    .color(theme.text_muted),
            )
            .child(
                text("YYYY-MM-DD")
                    .font(num_font(11.0, 400.0, 16.0))
                    .color(theme.text_faint),
            )
    };

    let since_invalid = matches!(
        form.error,
        Some((CustomRangeErrorField::Since | CustomRangeErrorField::Both, _))
    );
    let until_invalid = matches!(
        form.error,
        Some((CustomRangeErrorField::Until | CustomRangeErrorField::Both, _))
    );
    let since_err_desc = if since_invalid {
        form.error.as_ref().map(|(_, m)| m.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    let until_err_desc = if until_invalid {
        form.error.as_ref().map(|(_, m)| m.clone()).unwrap_or_default()
    } else {
        String::new()
    };

    let frame_date_input = |mut inner: El, focused: bool, is_invalid: bool| -> El {
        if is_invalid {
            inner = inner.described_by("custom-range-error");
        }
        let border_color = if is_invalid {
            theme.kit.c.danger.fg
        } else if focused {
            theme.accent
        } else {
            theme.control_border
        };
        row()
            .w_full()
            .h(32.0)
            .pl(6.0)
            .center_y()
            .radius(5.0)
            .fill(theme.kit.c.bg_base)
            .border(1.0, border_color)
            .child(el().grow(1.0).shrink().min_w(0.0).child(inner))
    };

    let since_input = frame_date_input(
        TextInput::new(&form.since)
            .placeholder("YYYY-MM-DD")
            .label("Start date (YYYY-MM-DD)")
            .description(since_err_desc)
            .plain()
            .height(30.0)
            .text_style(num_font(13.0, 400.0, 18.0))
            .invalid(since_invalid)
            .width(None)
            .on_edit(|s: &mut UsageApp| &mut s.custom_range_form.since)
            .on_key(|s: &mut UsageApp, ev, _| match ev.key {
                Key::Up => {
                    if step_date_edit(&mut s.custom_range_form.since, 1) {
                        s.custom_range_form.error = None;
                    } else {
                        s.custom_range_form.error = Some((
                            CustomRangeErrorField::Since,
                            "Enter start date as YYYY-MM-DD".to_string(),
                        ));
                    }
                    true
                }
                Key::Down => {
                    if step_date_edit(&mut s.custom_range_form.since, -1) {
                        s.custom_range_form.error = None;
                    } else {
                        s.custom_range_form.error = Some((
                            CustomRangeErrorField::Since,
                            "Enter start date as YYYY-MM-DD".to_string(),
                        ));
                    }
                    true
                }
                _ => false,
            })
            .build(&theme.kit)
            .key("custom-range-since"),
        form.since.focused,
        since_invalid,
    );

    let until_input = frame_date_input(
        TextInput::new(&form.until)
            .placeholder("YYYY-MM-DD")
            .label("End date (YYYY-MM-DD)")
            .description(until_err_desc)
            .plain()
            .height(30.0)
            .text_style(num_font(13.0, 400.0, 18.0))
            .invalid(until_invalid)
            .width(None)
            .on_edit(|s: &mut UsageApp| &mut s.custom_range_form.until)
            .on_key(|s: &mut UsageApp, ev, _| match ev.key {
                Key::Up => {
                    if step_date_edit(&mut s.custom_range_form.until, 1) {
                        s.custom_range_form.error = None;
                    } else {
                        s.custom_range_form.error = Some((
                            CustomRangeErrorField::Until,
                            "Enter end date as YYYY-MM-DD".to_string(),
                        ));
                    }
                    true
                }
                Key::Down => {
                    if step_date_edit(&mut s.custom_range_form.until, -1) {
                        s.custom_range_form.error = None;
                    } else {
                        s.custom_range_form.error = Some((
                            CustomRangeErrorField::Until,
                            "Enter end date as YYYY-MM-DD".to_string(),
                        ));
                    }
                    true
                }
                _ => false,
            })
            .build(&theme.kit)
            .key("custom-range-until"),
        form.until.focused,
        until_invalid,
    );

    let make_stepper = |key_prefix: &'static str, field_name: &'static str, is_since: bool| {
        let dec = row()
            .key(format!("{key_prefix}-prev"))
            .role("button")
            .label(format!("Previous {field_name} day"))
            .help("Subtract 1 day")
            .focusable(true)
            .w(24.0)
            .h(30.0)
            .center()
            .radius(4.0)
            .hover(theme.row_hover)
            .on_press(move |s: &mut UsageApp| {
                let ok = if is_since {
                    step_date_edit(&mut s.custom_range_form.since, -1)
                } else {
                    step_date_edit(&mut s.custom_range_form.until, -1)
                };
                if ok {
                    s.custom_range_form.error = None;
                } else {
                    s.custom_range_form.error = Some((
                        if is_since {
                            CustomRangeErrorField::Since
                        } else {
                            CustomRangeErrorField::Until
                        },
                        format!("Enter {field_name} date as YYYY-MM-DD"),
                    ));
                }
            })
            .child(
                text("−")
                    .font(ui_font(13.0, 500.0, 16.0))
                    .color(theme.text_muted),
            );
        let inc = row()
            .key(format!("{key_prefix}-next"))
            .role("button")
            .label(format!("Next {field_name} day"))
            .help("Add 1 day")
            .focusable(true)
            .w(24.0)
            .h(30.0)
            .center()
            .radius(4.0)
            .hover(theme.row_hover)
            .on_press(move |s: &mut UsageApp| {
                let ok = if is_since {
                    step_date_edit(&mut s.custom_range_form.since, 1)
                } else {
                    step_date_edit(&mut s.custom_range_form.until, 1)
                };
                if ok {
                    s.custom_range_form.error = None;
                } else {
                    s.custom_range_form.error = Some((
                        if is_since {
                            CustomRangeErrorField::Since
                        } else {
                            CustomRangeErrorField::Until
                        },
                        format!("Enter {field_name} date as YYYY-MM-DD"),
                    ));
                }
            })
            .child(
                text("+")
                    .font(ui_font(13.0, 500.0, 16.0))
                    .color(theme.text_muted),
            );
        row()
            .h(32.0)
            .radius(5.0)
            .fill(theme.seg_track)
            .border(1.0, theme.control_border)
            .center_y()
            .child(dec)
            .child(el().w(1.0).h(16.0).fill(theme.border_subtle))
            .child(inc)
    };

    let since_col = col()
        .grow(1.0)
        .shrink()
        .gap(4.0)
        .child(field_label_row("Start date"))
        .child(
            row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(el().grow(1.0).shrink().min_w(0.0).child(since_input))
                .child(make_stepper("custom-range-since", "start", true)),
        );

    let until_col = col()
        .grow(1.0)
        .shrink()
        .gap(4.0)
        .child(field_label_row("End date"))
        .child(
            row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(el().grow(1.0).shrink().min_w(0.0).child(until_input))
                .child(make_stepper("custom-range-until", "end", false)),
        );

    let scroll_body = col()
        .key("custom-range-scroll")
        .w_full()
        .max_h(scroll_max_h)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(12.0)
        .px(16.0)
        .pt(12.0)
        .pb(16.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border_subtle)
        .gap(16.0)
        .child(chips_section)
        .child(row().w_full().gap(12.0).child(since_col).child(until_col));

    let scroll_area = theme
        .kit
        .scroll_bar(scroll_body)
        .w_full()
        .min_h(0.0);

    let close_dialog = |s: &mut UsageApp| {
        s.custom_range_form.open = false;
        s.custom_range_form.error = None;
    };
    let footer_actions = row()
        .w_full()
        .justify_end()
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press(close_dialog)
                .build(&theme.kit),
        )
        .child(
            Button::new("Apply range")
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .on_press_tx(|s: &mut UsageApp, tx: &mut Tx| {
                    match s.custom_range_form.parse_dates() {
                        Ok((since_day, until_day)) => s.apply_custom_range(since_day, until_day),
                        Err((field, msg)) => {
                            s.custom_range_form.error = Some((field, msg));
                            let focus_key = match field {
                                CustomRangeErrorField::Until => "custom-range-until",
                                CustomRangeErrorField::Since | CustomRangeErrorField::Both => {
                                    "custom-range-since"
                                }
                            };
                            tx.focus(focus_key, true);
                        }
                    }
                })
                .build(&theme.kit)
                .default_button(),
        );

    let mut footer_bar = col()
        .key("custom-range-footer")
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border_subtle);
    if let Some((_, ref err)) = form.error {
        footer_bar = footer_bar.child(
            text(err.clone())
                .key("custom-range-error")
                .role("alert")
                .font(ui_font(12.0, 500.0, 16.0))
                .color(theme.kit.c.danger.fg),
        );
    }
    footer_bar = footer_bar.child(footer_actions);

    let body = col().w_full().child(scroll_area).child(footer_bar);

    Dialog::new("custom-range", "Custom date range")
        .description("Choose the first and last dates to include")
        .open(true)
        .width(dialog_w)
        .fit()
        .child(body)
        .on_close(close_dialog)
        .build(&theme.kit, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn custom_range_form_validates_format_order_and_year_bounds() {
        let mut form = CustomRangeForm::default();
        form.open_with("2026-01-01", "2026-01-31");
        assert_eq!(
            form.parse_dates().unwrap(),
            ("2026-01-01".to_string(), "2026-01-31".to_string())
        );

        form.open_with("0026-01-01", "2026-01-31");
        assert!(form.parse_dates().is_err());

        form.open_with("2026-01-01", "2200-01-01");
        assert!(form.parse_dates().is_err());

        form.open_with("2026-02-01", "2026-01-01");
        assert!(form.parse_dates().is_err());

        form.open_with("not-a-date", "2026-01-01");
        assert!(form.parse_dates().is_err());
    }

    #[test]
    fn calendar_presets_cover_month_and_ytd() {
        let now_ms = Utc
            .with_ymd_and_hms(2026, 3, 15, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let presets = calendar_presets(now_ms);
        assert_eq!(presets[0].0, "This month");
        assert_eq!(presets[0].1, "2026-03-01");
        assert_eq!(presets[1].0, "Last month");
        assert_eq!(presets[1].1, "2026-02-01");
        assert_eq!(presets[1].2, "2026-02-28");
        assert_eq!(presets[2].0, "Year to date");
        assert_eq!(presets[2].1, "2026-01-01");
    }

    #[test]
    fn step_date_edit_preserves_partial_draft_and_steps_valid_dates() {
        let mut draft = TextEdit::new("2026-11-");
        assert!(!step_date_edit(&mut draft, 1));
        assert_eq!(draft.text, "2026-11-");

        let mut valid = TextEdit::new("2026-11-14");
        assert!(step_date_edit(&mut valid, 1));
        assert_eq!(valid.text, "2026-11-15");
    }
}
