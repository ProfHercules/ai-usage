use chrono::{Datelike, Duration, NaiveDate};
use rune::{El, TextEdit, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, TextInput};

use crate::usage::format::{local_day_string, local_today, parse_ymd};

use super::UsageApp;
use super::theme::{UsageTheme, tnum};

#[derive(Default)]
pub struct CustomRangeForm {
    pub open: bool,
    pub since: TextEdit,
    pub until: TextEdit,
    pub error: Option<String>,
}

impl CustomRangeForm {
    pub fn open_with(&mut self, since_day: &str, until_day: &str) {
        self.open = true;
        self.error = None;
        self.since = TextEdit::new(since_day);
        self.until = TextEdit::new(until_day);
    }

    pub fn parse_dates(&self) -> Result<(String, String), String> {
        let Some(since) = parse_ymd(&self.since.text) else {
            return Err("Use YYYY-MM-DD format (e.g. 2026-01-15).".to_string());
        };
        let Some(until) = parse_ymd(&self.until.text) else {
            return Err("Use YYYY-MM-DD format (e.g. 2026-01-15).".to_string());
        };
        if !(2000..=2100).contains(&since.year()) || !(2000..=2100).contains(&until.year()) {
            return Err("Dates must be between 2000-01-01 and 2100-12-31.".to_string());
        }
        if since > until {
            return Err("Start date must be on or before end date.".to_string());
        }
        Ok((
            since.format("%Y-%m-%d").to_string(),
            until.format("%Y-%m-%d").to_string(),
        ))
    }
}

fn preset_ranges(now_ms: i64, earliest_day: Option<&str>) -> [(&'static str, String, String); 6] {
    let today = local_today(now_ms);
    let fmt = |d: NaiveDate| d.format("%Y-%m-%d").to_string();

    let this_month_start = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
    let prev_month_end = this_month_start - Duration::days(1);
    let prev_month_start =
        NaiveDate::from_ymd_opt(prev_month_end.year(), prev_month_end.month(), 1)
            .unwrap_or(prev_month_end);
    let ytd_start = NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap_or(today);
    let six_m_start = today - Duration::days(179);
    let one_y_start = today - Duration::days(364);
    let min_date = NaiveDate::from_ymd_opt(2000, 1, 1).unwrap_or(today);
    let all_start = earliest_day
        .and_then(parse_ymd)
        .map(|d| d.max(min_date).min(today))
        .unwrap_or(one_y_start);

    [
        ("This month", fmt(this_month_start), fmt(today)),
        ("Last month", fmt(prev_month_start), fmt(prev_month_end)),
        ("YTD", fmt(ytd_start), fmt(today)),
        ("Last 6m", fmt(six_m_start), fmt(today)),
        ("Last year", fmt(one_y_start), fmt(today)),
        ("All time", fmt(all_start), fmt(today)),
    ]
}

pub fn build_custom_range_dialog(state: &UsageApp, theme: &UsageTheme, layer: &mut Vec<El>) {
    let form = &state.custom_range_form;
    if !form.open {
        return;
    }

    let now_ms = state.reference_now_ms();
    let earliest_day = state.earliest_record_ms().map(local_day_string);
    let presets = preset_ranges(now_ms, earliest_day.as_deref());
    let make_chip = |label: &'static str, since: String, until: String| {
        row()
            .key(format!("preset-chip-{label}"))
            .h(26.0)
            .px(10.0)
            .radius(6.0)
            .center()
            .fill(theme.seg_track)
            .border(1.0, theme.border_subtle)
            .hover(theme.seg_active)
            .on_press(move |s: &mut UsageApp| {
                s.custom_range_form.since = TextEdit::new(&since);
                s.custom_range_form.until = TextEdit::new(&until);
                s.custom_range_form.error = None;
            })
            .child(text(label).font(tnum(11.5, 500.0, 14.0)).color(theme.text))
    };

    let [p0, p1, p2, p3, p4, p5] = presets;
    let chips_section = col()
        .w_full()
        .gap(6.0)
        .child(
            text("Quick presets")
                .font(tnum(11.5, 500.0, 15.0))
                .color(theme.text_muted),
        )
        .child(
            row()
                .w_full()
                .gap(6.0)
                .child(make_chip(p0.0, p0.1, p0.2))
                .child(make_chip(p1.0, p1.1, p1.2))
                .child(make_chip(p2.0, p2.1, p2.2))
                .child(make_chip(p3.0, p3.1, p3.2)),
        )
        .child(
            row()
                .w_full()
                .gap(6.0)
                .child(make_chip(p4.0, p4.1, p4.2))
                .child(make_chip(p5.0, p5.1, p5.2)),
        );

    let field_label = |label: &str| {
        text(label)
            .font(tnum(11.5, 500.0, 15.0))
            .color(theme.text_muted)
    };

    let since_col = col()
        .grow(1.0)
        .shrink()
        .gap(5.0)
        .child(field_label("Start date"))
        .child(
            TextInput::new(&form.since)
                .placeholder("YYYY-MM-DD")
                .width(None)
                .on_edit(|s: &mut UsageApp| &mut s.custom_range_form.since)
                .build(&theme.kit)
                .key("custom-range-since"),
        );

    let until_col = col()
        .grow(1.0)
        .shrink()
        .gap(5.0)
        .child(field_label("End date"))
        .child(
            TextInput::new(&form.until)
                .placeholder("YYYY-MM-DD")
                .width(None)
                .on_edit(|s: &mut UsageApp| &mut s.custom_range_form.until)
                .build(&theme.kit)
                .key("custom-range-until"),
        );

    let mut body = col()
        .w_full()
        .px(18.0)
        .pb(18.0)
        .gap(14.0)
        .child(chips_section)
        .child(row().w_full().gap(10.0).child(since_col).child(until_col));

    if let Some(ref err) = form.error {
        body = body.child(
            text(err.clone())
                .font(tnum(11.5, 500.0, 16.0))
                .color(theme.kit.c.danger.fg),
        );
    }

    let close_dialog = |s: &mut UsageApp| {
        s.custom_range_form.open = false;
        s.custom_range_form.error = None;
    };
    body = body.child(
        row()
            .w_full()
            .pt(2.0)
            .justify_end()
            .gap(8.0)
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Regular)
                    .on_press(close_dialog)
                    .build(&theme.kit),
            )
            .child(
                Button::new("Apply range")
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Regular)
                    .on_press(|s: &mut UsageApp| match s.custom_range_form.parse_dates() {
                        Ok((since_day, until_day)) => s.apply_custom_range(since_day, until_day),
                        Err(msg) => s.custom_range_form.error = Some(msg),
                    })
                    .build(&theme.kit),
            ),
    );

    Dialog::new("custom-range", "Custom date range")
        .description("Choose an inclusive start and end date (YYYY-MM-DD).")
        .open(true)
        .width(460.0)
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
    fn preset_ranges_cover_month_ytd_and_all_time() {
        let now_ms = Utc
            .with_ymd_and_hms(2026, 3, 15, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let presets = preset_ranges(now_ms, Some("2025-06-01"));
        assert_eq!(presets[0].0, "This month");
        assert_eq!(presets[0].1, "2026-03-01");
        assert_eq!(presets[1].0, "Last month");
        assert_eq!(presets[1].1, "2026-02-01");
        assert_eq!(presets[1].2, "2026-02-28");
        assert_eq!(presets[2].0, "YTD");
        assert_eq!(presets[2].1, "2026-01-01");
        assert_eq!(presets[5].0, "All time");
        assert_eq!(presets[5].1, "2025-06-01");
    }
}
