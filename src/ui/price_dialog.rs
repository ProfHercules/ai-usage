use std::collections::{BTreeMap, HashSet};

use rune::{El, ScrollSpec, TextEdit, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, TextInput};

use crate::usage::settings::ModelPriceOverride;

use super::UsageApp;
use super::theme::{UsageTheme, num_font, ui_font};

pub type ParsedPriceSubmission = (String, Option<String>, Option<ModelPriceOverride>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceErrorField {
    Model,
    Alias,
    Input,
    Output,
    CacheRead,
    CacheWrite,
    Form,
}

#[derive(Clone)]
pub struct RemovedPriceEntry {
    pub model: String,
    pub alias: Option<String>,
    pub price: Option<ModelPriceOverride>,
}

#[derive(Default)]
pub struct PriceDialogForm {
    pub open: bool,
    pub editing_model: Option<String>,
    pub model: TextEdit,
    pub alias_target: TextEdit,
    pub input_per_m: TextEdit,
    pub output_per_m: TextEdit,
    pub cache_read_per_m: TextEdit,
    pub cache_write_per_m: TextEdit,
    pub error: Option<(PriceErrorField, String)>,
    pub last_removed: Option<RemovedPriceEntry>,
}

impl PriceDialogForm {
    pub fn open_for(
        &mut self,
        model_name: Option<&str>,
        overrides: &BTreeMap<String, ModelPriceOverride>,
        aliases: &BTreeMap<String, String>,
    ) {
        self.open = true;
        self.error = None;
        let name = model_name.unwrap_or("").trim();
        self.editing_model = (!name.is_empty()).then(|| name.to_string());
        let norm_key = name.to_ascii_lowercase();
        self.model = TextEdit::new(name);
        if let Some(ov) = overrides.get(&norm_key).or_else(|| overrides.get(name)) {
            self.input_per_m = TextEdit::new(format!("{}", ov.input_per_million));
            self.output_per_m = TextEdit::new(format!("{}", ov.output_per_million));
            self.cache_read_per_m = TextEdit::new(
                ov.cache_read_per_million
                    .map(|v| format!("{v}"))
                    .unwrap_or_default(),
            );
            self.cache_write_per_m = TextEdit::new(
                ov.cache_write_per_million
                    .map(|v| format!("{v}"))
                    .unwrap_or_default(),
            );
        } else {
            self.input_per_m = TextEdit::new("");
            self.output_per_m = TextEdit::new("");
            self.cache_read_per_m = TextEdit::new("");
            self.cache_write_per_m = TextEdit::new("");
        }
        let alias_val = aliases
            .get(name)
            .or_else(|| {
                aliases
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v)
            })
            .map(String::as_str)
            .unwrap_or("");
        self.alias_target = TextEdit::new(alias_val);
    }

    pub fn parse_submission_fields_typed(
        &self,
    ) -> Result<ParsedPriceSubmission, (PriceErrorField, String)> {
        let model = self.model.text.trim().to_string();
        if model.is_empty() {
            return Err((PriceErrorField::Model, "Enter a model ID first".to_string()));
        }
        let alias = {
            let a = self.alias_target.text.trim();
            if a.is_empty() {
                None
            } else if a.eq_ignore_ascii_case(&model) {
                return Err((
                    PriceErrorField::Alias,
                    "Alias target cannot match the model ID".to_string(),
                ));
            } else {
                Some(a.to_string())
            }
        };

        let in_str = self.input_per_m.text.trim();
        let out_str = self.output_per_m.text.trim();
        let cr_str = self.cache_read_per_m.text.trim();
        let cw_str = self.cache_write_per_m.text.trim();

        let has_any_price =
            !in_str.is_empty() || !out_str.is_empty() || !cr_str.is_empty() || !cw_str.is_empty();

        let price = if has_any_price {
            let parse_num =
                |raw: &str, label: &str, field: PriceErrorField| -> Result<f64, (PriceErrorField, String)> {
                    if raw.is_empty() {
                        return Err((field, format!("{label} is required when setting custom rates")));
                    }
                    let v = raw
                        .parse::<f64>()
                        .map_err(|_| (field, format!("{label} must be a valid number")))?;
                    if !v.is_finite()
                        || !(0.0..=crate::usage::settings::MAX_PRICE_PER_MILLION_USD).contains(&v)
                    {
                        return Err((
                            field,
                            format!("{label} must be between 0 and 1,000,000"),
                        ));
                    }
                    Ok(v)
                };
            let input_per_million = parse_num(in_str, "Input ($/1M)", PriceErrorField::Input)?;
            let output_per_million = parse_num(out_str, "Output ($/1M)", PriceErrorField::Output)?;
            let cache_read_per_million = if cr_str.is_empty() {
                None
            } else {
                Some(parse_num(
                    cr_str,
                    "Cache read ($/1M)",
                    PriceErrorField::CacheRead,
                )?)
            };
            let cache_write_per_million = if cw_str.is_empty() {
                None
            } else {
                Some(parse_num(
                    cw_str,
                    "Cache write ($/1M)",
                    PriceErrorField::CacheWrite,
                )?)
            };
            Some(ModelPriceOverride {
                input_per_million,
                output_per_million,
                cache_read_per_million,
                cache_write_per_million,
            })
        } else {
            None
        };

        if alias.is_none() && price.is_none() {
            return Err((
                PriceErrorField::Input,
                "Enter an alias target or input and output USD per 1M rates".to_string(),
            ));
        }
        Ok((model, alias, price))
    }

    pub fn parse_submission_fields(
        &self,
    ) -> Result<(String, Option<String>, Option<ModelPriceOverride>), String> {
        self.parse_submission_fields_typed().map_err(|(_, msg)| msg)
    }

    pub fn parse_submission(
        &self,
        existing_aliases: &BTreeMap<String, String>,
    ) -> Result<(String, Option<String>, Option<ModelPriceOverride>), String> {
        let (model, alias, price) = self.parse_submission_fields()?;
        if let Some(ref target) = alias {
            validate_alias_target(&model, target, existing_aliases)?;
        }
        Ok((model, alias, price))
    }
}

fn validate_alias_target(
    model: &str,
    target: &str,
    existing_aliases: &BTreeMap<String, String>,
) -> Result<(), String> {
    if target.eq_ignore_ascii_case(model) {
        return Err("Alias target cannot match the model ID".to_string());
    }
    let mut cursor = target;
    let mut visited = HashSet::new();
    while let Some((_, next)) = existing_aliases
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(cursor))
    {
        let next = next.trim();
        if next.eq_ignore_ascii_case(model) {
            return Err(format!(
                "Alias cycle detected: {model} → {target} loops back to {model}"
            ));
        }
        if !visited.insert(cursor.to_ascii_lowercase()) {
            return Err(format!(
                "Alias cycle detected: {target} points into an existing cycle"
            ));
        }
        cursor = next;
    }
    Ok(())
}

fn apply_price_dialog_submission(
    settings: &mut crate::usage::settings::AppSettings,
    editing_model: Option<&str>,
    model: &str,
    alias: Option<String>,
    price: Option<ModelPriceOverride>,
) -> Result<(), String> {
    let editing_same = editing_model.is_some_and(|m| m.eq_ignore_ascii_case(model));
    let norm_key = model.to_ascii_lowercase();
    if let Some(ref target) = alias {
        if let Some(old_model) = editing_model
            && !old_model.eq_ignore_ascii_case(&norm_key)
        {
            let mut filtered = settings.model_aliases.clone();
            filtered.retain(|k, _| !k.eq_ignore_ascii_case(old_model));
            validate_alias_target(&norm_key, target, &filtered)?;
        } else {
            validate_alias_target(&norm_key, target, &settings.model_aliases)?;
        }
    }
    if let Some(old_model) = editing_model
        && !old_model.eq_ignore_ascii_case(&norm_key)
    {
        settings
            .model_aliases
            .retain(|k, _| !k.eq_ignore_ascii_case(old_model));
        settings
            .price_overrides
            .retain(|k, _| !k.eq_ignore_ascii_case(old_model));
    }
    match alias {
        Some(target) => {
            settings
                .model_aliases
                .retain(|k, _| !k.eq_ignore_ascii_case(&norm_key));
            settings.model_aliases.insert(norm_key.clone(), target);
        }
        None if editing_same => {
            settings
                .model_aliases
                .retain(|k, _| !k.eq_ignore_ascii_case(&norm_key));
        }
        None => {}
    }
    if let Some(ov) = price {
        settings
            .price_overrides
            .retain(|k, _| !k.eq_ignore_ascii_case(&norm_key));
        settings.price_overrides.insert(norm_key, ov);
    } else if editing_same {
        settings
            .price_overrides
            .retain(|k, _| !k.eq_ignore_ascii_case(&norm_key));
    }
    Ok(())
}

pub fn build_price_dialog(
    state: &UsageApp,
    viewport_size: (f32, f32),
    theme: &UsageTheme,
    layer: &mut Vec<El>,
) {
    let form = &state.price_form;
    if !form.open {
        return;
    }
    let (win_w, win_h) = viewport_size;
    let dialog_w = 600.0_f32.min((win_w - 32.0).max(320.0));
    let scroll_max_h = (win_h - if form.error.is_some() { 220.0 } else { 196.0 }).clamp(96.0, 420.0);
    let compact_rates = dialog_w < 540.0;
    let overrides = &state.settings.price_overrides;
    let aliases = &state.settings.model_aliases;

    let field_label = |label: &str| {
        text(label)
            .font(ui_font(12.0, 500.0, 16.0))
            .color(theme.text_muted)
    };

    let err_field = form.error.as_ref().map(|(f, _)| *f);
    let err_text_for = |field: PriceErrorField| -> String {
        form.error
            .as_ref()
            .filter(|(f, _)| *f == field)
            .map(|(_, msg)| msg.clone())
            .unwrap_or_default()
    };
    let frame_input = |mut inner: El, focused: bool, is_invalid: bool| -> El {
        if is_invalid {
            inner = inner.described_by("price-dialog-error");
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

    let model_input = col()
        .grow(1.0)
        .shrink()
        .gap(4.0)
        .child(field_label("Model ID"))
        .child(frame_input(
            TextInput::new(&form.model)
                .placeholder("claude-opus-5-5")
                .label("Model ID")
                .description(err_text_for(PriceErrorField::Model))
                .plain()
                .height(30.0)
                .text_style(ui_font(13.0, 400.0, 18.0))
                .invalid(err_field == Some(PriceErrorField::Model))
                .width(None)
                .on_edit(|s: &mut UsageApp| &mut s.price_form.model)
                .build(&theme.kit)
                .key("price-model-input"),
            form.model.focused,
            err_field == Some(PriceErrorField::Model),
        ));

    let alias_input = col()
        .grow(1.0)
        .shrink()
        .gap(4.0)
        .child(field_label("Alias target (optional)"))
        .child(frame_input(
            TextInput::new(&form.alias_target)
                .placeholder("e.g. claude-opus-4-5")
                .label("Alias target")
                .description(err_text_for(PriceErrorField::Alias))
                .plain()
                .height(30.0)
                .text_style(ui_font(13.0, 400.0, 18.0))
                .invalid(err_field == Some(PriceErrorField::Alias))
                .width(None)
                .on_edit(|s: &mut UsageApp| &mut s.price_form.alias_target)
                .build(&theme.kit)
                .key("price-alias-input"),
            form.alias_target.focused,
            err_field == Some(PriceErrorField::Alias),
        ));

    let input_field = col()
        .grow(1.0)
        .shrink()
        .gap(4.0)
        .child(field_label("Input ($/1M)"))
        .child(frame_input(
            TextInput::new(&form.input_per_m)
                .placeholder("e.g. 5.00")
                .label("Input USD per million tokens")
                .description(err_text_for(PriceErrorField::Input))
                .plain()
                .height(30.0)
                .text_style(num_font(13.0, 400.0, 18.0))
                .invalid(err_field == Some(PriceErrorField::Input))
                .width(None)
                .on_edit(|s: &mut UsageApp| &mut s.price_form.input_per_m)
                .build(&theme.kit)
                .key("price-input-rate"),
            form.input_per_m.focused,
            err_field == Some(PriceErrorField::Input),
        ));
    let output_field = col()
        .grow(1.0)
        .shrink()
        .gap(4.0)
        .child(field_label("Output ($/1M)"))
        .child(frame_input(
            TextInput::new(&form.output_per_m)
                .placeholder("e.g. 15.00")
                .label("Output USD per million tokens")
                .description(err_text_for(PriceErrorField::Output))
                .plain()
                .height(30.0)
                .text_style(num_font(13.0, 400.0, 18.0))
                .invalid(err_field == Some(PriceErrorField::Output))
                .width(None)
                .on_edit(|s: &mut UsageApp| &mut s.price_form.output_per_m)
                .build(&theme.kit)
                .key("price-output-rate"),
            form.output_per_m.focused,
            err_field == Some(PriceErrorField::Output),
        ));
    let cache_read_field = col()
        .grow(1.0)
        .shrink()
        .gap(4.0)
        .child(field_label("Cache read ($/1M)"))
        .child(frame_input(
            TextInput::new(&form.cache_read_per_m)
                .placeholder("Auto")
                .label("Cache read USD per million tokens")
                .description(err_text_for(PriceErrorField::CacheRead))
                .plain()
                .height(30.0)
                .text_style(num_font(13.0, 400.0, 18.0))
                .invalid(err_field == Some(PriceErrorField::CacheRead))
                .width(None)
                .on_edit(|s: &mut UsageApp| &mut s.price_form.cache_read_per_m)
                .build(&theme.kit)
                .key("price-cr-rate"),
            form.cache_read_per_m.focused,
            err_field == Some(PriceErrorField::CacheRead),
        ));
    let cache_write_field = col()
        .grow(1.0)
        .shrink()
        .gap(4.0)
        .child(field_label("Cache write ($/1M)"))
        .child(frame_input(
            TextInput::new(&form.cache_write_per_m)
                .placeholder("Auto")
                .label("Cache write USD per million tokens")
                .description(err_text_for(PriceErrorField::CacheWrite))
                .plain()
                .height(30.0)
                .text_style(num_font(13.0, 400.0, 18.0))
                .invalid(err_field == Some(PriceErrorField::CacheWrite))
                .width(None)
                .on_edit(|s: &mut UsageApp| &mut s.price_form.cache_write_per_m)
                .build(&theme.kit)
                .key("price-cw-rate"),
            form.cache_write_per_m.focused,
            err_field == Some(PriceErrorField::CacheWrite),
        ));

    let rate_row = if compact_rates {
        col()
            .w_full()
            .gap(12.0)
            .child(
                row()
                    .w_full()
                    .gap(12.0)
                    .child(input_field)
                    .child(output_field),
            )
            .child(
                row()
                    .w_full()
                    .gap(12.0)
                    .child(cache_read_field)
                    .child(cache_write_field),
            )
    } else {
        row()
            .w_full()
            .gap(12.0)
            .child(input_field)
            .child(output_field)
            .child(cache_read_field)
            .child(cache_write_field)
    };

    let typed_model = form.model.text.trim();
    let typed_norm = typed_model.to_ascii_lowercase();
    let will_overwrite = !typed_model.is_empty()
        && (overrides
            .keys()
            .any(|k| k.eq_ignore_ascii_case(&typed_norm))
            || aliases
                .keys()
                .any(|k| k.eq_ignore_ascii_case(&typed_norm)));

    let helper_note = if will_overwrite {
        format!("Saving updates the existing custom entry for {typed_model}")
    } else {
        "Set both input and output rates, or an alias; blank cache rates use standard multipliers"
            .to_string()
    };

    let form_col = col()
        .w_full()
        .gap(12.0)
        .child(
            row()
                .w_full()
                .gap(12.0)
                .child(model_input)
                .child(alias_input),
        )
        .child(rate_row)
        .child(
            text(helper_note)
                .font(ui_font(12.0, 400.0, 16.0))
                .color(theme.text_faint),
        );

    let mut keys: Vec<String> = aliases.keys().cloned().collect();
    for k in overrides.keys() {
        if !aliases.keys().any(|a| a.eq_ignore_ascii_case(k)) {
            keys.push(k.clone());
        }
    }
    keys.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });

    let mut list_col = col().w_full().gap(8.0);
    if let Some(ref removed) = form.last_removed {
        let undo_entry = removed.clone();
        list_col = list_col.child(
            row()
                .key("price-undo-banner")
                .role("status")
                .w_full()
                .px(12.0)
                .py(8.0)
                .radius(5.0)
                .fill(theme.surface_raised)
                .border(1.0, theme.border)
                .justify_between()
                .center_y()
                .gap(12.0)
                .child(
                    text(format!("Removed custom entry for {}", removed.model))
                        .font(ui_font(12.0, 400.0, 16.0))
                        .color(theme.text_muted),
                )
                .child(
                    Button::new("Undo")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UsageApp| {
                            let entry = undo_entry.clone();
                            let saved = s.update_settings_if_live(|settings| {
                                let norm = entry.model.to_ascii_lowercase();
                                if let Some(target) = entry.alias {
                                    settings.model_aliases.insert(norm.clone(), target);
                                }
                                if let Some(ov) = entry.price {
                                    settings.price_overrides.insert(norm, ov);
                                }
                            });
                            if saved {
                                s.price_form.last_removed = None;
                                s.price_form.error = None;
                                s.recompute();
                                s.sync_tray();
                            }
                        })
                        .build(&theme.kit),
                ),
        );
    }

    if keys.is_empty() {
        list_col = list_col.child(
            text("No custom prices saved yet")
                .font(ui_font(12.0, 400.0, 16.0))
                .color(theme.text_muted),
        );
    } else {
        list_col = list_col.child(
            text("Saved overrides")
                .font(ui_font(12.0, 500.0, 16.0))
                .color(theme.text_muted),
        );
        for name in keys {
            let norm = name.to_ascii_lowercase();
            let mut desc_parts = Vec::new();
            let existing_alias = aliases
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&name))
                .map(|(_, v)| v.clone());
            let existing_ov = overrides
                .get(&norm)
                .or_else(|| overrides.get(&name))
                .cloned();
            if let Some(ref target) = existing_alias {
                desc_parts.push(format!("→ {target}"));
            }
            if let Some(ref ov) = existing_ov {
                desc_parts.push(format!(
                    "In ${:.2} · Out ${:.2} / 1M",
                    ov.input_per_million, ov.output_per_million
                ));
            }
            let n1 = name.clone();
            let n2 = norm;
            let removed_snapshot = RemovedPriceEntry {
                model: name.clone(),
                alias: existing_alias,
                price: existing_ov,
            };
            list_col = list_col.child(
                row()
                    .key(format!("override-row-{name}"))
                    .w_full()
                    .px(12.0)
                    .py(8.0)
                    .radius(5.0)
                    .fill(theme.surface_raised)
                    .border(1.0, theme.border_subtle)
                    .justify_between()
                    .center_y()
                    .gap(12.0)
                    .child(
                        col()
                            .grow(1.0)
                            .shrink()
                            .gap(2.0)
                            .child(
                                text(name.clone())
                                    .font(ui_font(13.0, 500.0, 18.0))
                                    .color(theme.text)
                                    .truncate(),
                            )
                            .child(
                                text(desc_parts.join(" · "))
                                    .font(num_font(12.0, 400.0, 16.0))
                                    .color(theme.text_muted),
                            ),
                    )
                    .child(
                        row()
                            .gap(8.0)
                            .child(
                                Button::new("Edit")
                                    .variant(ButtonVariant::Neutral)
                                    .control_size(ControlSize::Small)
                                    .on_press(move |s: &mut UsageApp| {
                                        s.price_form.open_for(
                                            Some(&n1),
                                            &s.settings.price_overrides,
                                            &s.settings.model_aliases,
                                        );
                                    })
                                    .build(&theme.kit),
                            )
                            .child(
                                Button::new("Remove")
                                    .variant(ButtonVariant::Danger)
                                    .control_size(ControlSize::Small)
                                    .on_press(move |s: &mut UsageApp| {
                                        let saved = s.update_settings_if_live(|settings| {
                                            settings
                                                .model_aliases
                                                .retain(|k, _| !k.eq_ignore_ascii_case(&n2));
                                            settings
                                                .price_overrides
                                                .retain(|k, _| !k.eq_ignore_ascii_case(&n2));
                                        });
                                        if saved {
                                            s.price_form.error = None;
                                            s.price_form.last_removed =
                                                Some(removed_snapshot.clone());
                                            s.recompute();
                                            s.sync_tray();
                                        } else {
                                            s.price_form.error = Some((
                                                PriceErrorField::Form,
                                                "Could not save settings; check file permissions and try again"
                                                    .to_string(),
                                            ));
                                        }
                                    })
                                    .build(&theme.kit),
                            ),
                    ),
            );
        }
    }

    let save_label = if will_overwrite {
        "Update override"
    } else {
        "Save override"
    };
    let footer_actions = row()
        .w_full()
        .justify_end()
        .center_y()
        .gap(8.0)
        .child(
            Button::new("Done")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut UsageApp| {
                    s.price_form.open = false;
                    s.price_form.last_removed = None;
                    s.price_form.error = None;
                })
                .build(&theme.kit),
        )
        .child(
            Button::new(save_label)
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .on_press_tx(|s: &mut UsageApp, tx: &mut Tx| {
                    match s.price_form.parse_submission_fields_typed() {
                        Ok((model, alias, price)) => {
                            let editing_model = s.price_form.editing_model.clone();
                            match s.try_update_settings_if_live(|settings| {
                                apply_price_dialog_submission(
                                    settings,
                                    editing_model.as_deref(),
                                    &model,
                                    alias,
                                    price,
                                )
                            }) {
                                Ok(true) => {
                                    s.price_form.error = None;
                                    s.price_form.last_removed = None;
                                    s.price_form.open_for(
                                        None,
                                        &s.settings.price_overrides,
                                        &s.settings.model_aliases,
                                    );
                                    s.recompute();
                                    s.sync_tray();
                                }
                                Ok(false) => {
                                    s.price_form.error = Some((
                                        PriceErrorField::Form,
                                        "Could not save settings; check file permissions and try again"
                                            .to_string(),
                                    ));
                                }
                                Err(msg) => {
                                    s.price_form.error = Some((PriceErrorField::Alias, msg));
                                    tx.focus("price-alias-input", true);
                                }
                            }
                        }
                        Err((field, msg)) => {
                            s.price_form.error = Some((field, msg));
                            let key = match field {
                                PriceErrorField::Model => "price-model-input",
                                PriceErrorField::Alias => "price-alias-input",
                                PriceErrorField::Input | PriceErrorField::Form => {
                                    "price-input-rate"
                                }
                                PriceErrorField::Output => "price-output-rate",
                                PriceErrorField::CacheRead => "price-cr-rate",
                                PriceErrorField::CacheWrite => "price-cw-rate",
                            };
                            tx.focus(key, true);
                        }
                    }
                })
                .build(&theme.kit)
                .default_button(),
        );

    let mut footer_bar = col()
        .key("price-dialog-footer")
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border_subtle);
    if let Some((_, ref err)) = form.error {
        footer_bar = footer_bar.child(
            text(err.clone())
                .key("price-dialog-error")
                .role("alert")
                .font(ui_font(12.0, 500.0, 16.0))
                .color(theme.kit.c.danger.fg),
        );
    }
    footer_bar = footer_bar.child(footer_actions);

    let scroll_body = col()
        .key("price-dialog-scroll")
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
        .child(form_col)
        .child(el().w_full().h(1.0).fill(theme.border_subtle))
        .child(list_col);

    let scroll_area = theme
        .kit
        .scroll_bar(scroll_body)
        .w_full()
        .min_h(0.0);

    let body = col().w_full().child(scroll_area).child(footer_bar);

    Dialog::new("price-overrides", "Custom model prices")
        .description("Override per-million USD rates or map a model alias")
        .open(true)
        .width(dialog_w)
        .fit()
        .child(body)
        .on_close(|s: &mut UsageApp| {
            s.price_form.open = false;
            s.price_form.last_removed = None;
            s.price_form.error = None;
        })
        .build(&theme.kit, layer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_dialog_validates_rates_and_rejects_alias_cycles() {
        let mut aliases = BTreeMap::new();
        aliases.insert("m2".to_string(), "m3".to_string());
        aliases.insert("m3".to_string(), "m1".to_string());

        let mut form = PriceDialogForm {
            model: TextEdit::new("m1"),
            alias_target: TextEdit::new("m2"),
            ..Default::default()
        };
        let err = form.parse_submission(&aliases).unwrap_err();
        assert!(err.contains("cycle"), "unexpected error: {err}");

        let mut pre_cycle = BTreeMap::new();
        pre_cycle.insert("b".to_string(), "c".to_string());
        pre_cycle.insert("c".to_string(), "b".to_string());
        let into_cycle = PriceDialogForm {
            model: TextEdit::new("a"),
            alias_target: TextEdit::new("b"),
            ..Default::default()
        };
        assert!(into_cycle.parse_submission(&pre_cycle).is_err());

        form.alias_target = TextEdit::new("claude-opus-4-6");
        form.input_per_m = TextEdit::new("5.0");
        form.output_per_m = TextEdit::new("25.0");
        form.cache_read_per_m = TextEdit::new("0.5");
        let (model, alias, price) = form.parse_submission(&aliases).unwrap();
        assert_eq!(model, "m1");
        assert_eq!(alias.as_deref(), Some("claude-opus-4-6"));
        let ov = price.unwrap();
        assert_eq!(ov.input_per_million, 5.0);
        assert_eq!(ov.output_per_million, 25.0);
        assert_eq!(ov.cache_read_per_million, Some(0.5));

        form.input_per_m = TextEdit::new("-1.0");
        assert!(form.parse_submission(&aliases).is_err());

        form.input_per_m = TextEdit::new("1e308");
        assert!(form.parse_submission(&aliases).is_err());

        let mut overrides = BTreeMap::new();
        overrides.insert("m1".to_string(), ov.clone());
        let mut loaded = PriceDialogForm::default();
        loaded.open_for(Some("m1"), &overrides, &aliases);
        assert!(loaded.open);
        assert_eq!(loaded.editing_model.as_deref(), Some("m1"));
        assert_eq!(loaded.input_per_m.text, "5");
        assert_eq!(loaded.output_per_m.text, "25");

        let mut settings = crate::usage::settings::AppSettings::default();
        settings
            .price_overrides
            .insert("m1".to_string(), ov.clone());
        apply_price_dialog_submission(
            &mut settings,
            None,
            "m1",
            Some("claude-opus-4-6".to_string()),
            None,
        )
        .unwrap();
        assert!(settings.price_overrides.contains_key("m1"));
        assert_eq!(
            settings.model_aliases.get("m1").map(String::as_str),
            Some("claude-opus-4-6")
        );
        apply_price_dialog_submission(
            &mut settings,
            Some("m1"),
            "M1",
            Some("claude-sonnet-4-6".to_string()),
            None,
        )
        .unwrap();
        assert!(!settings.model_aliases.contains_key("M1"));
        assert_eq!(
            settings.model_aliases.get("m1").map(String::as_str),
            Some("claude-sonnet-4-6")
        );

        let mut mixed_aliases = BTreeMap::new();
        mixed_aliases.insert("Claude-Opus-5-5".to_string(), "claude-opus-4-6".to_string());
        let mut mixed_form = PriceDialogForm::default();
        mixed_form.open_for(Some("claude-opus-5-5"), &BTreeMap::new(), &mixed_aliases);
        assert_eq!(mixed_form.alias_target.text, "claude-opus-4-6");
        mixed_form.input_per_m = TextEdit::new("6.0");
        mixed_form.output_per_m = TextEdit::new("30.0");
        let (mm, ma, mp) = mixed_form.parse_submission_fields().unwrap();
        let mut mixed_settings = crate::usage::settings::AppSettings::default();
        mixed_settings.model_aliases = mixed_aliases;
        apply_price_dialog_submission(
            &mut mixed_settings,
            mixed_form.editing_model.as_deref(),
            &mm,
            ma,
            mp,
        )
        .unwrap();
        assert_eq!(
            mixed_settings
                .model_aliases
                .get("claude-opus-5-5")
                .map(String::as_str),
            Some("claude-opus-4-6")
        );

        let now_ms = chrono::Utc::now().timestamp_millis();
        let rec = crate::usage::types::UsageRecord {
            provider: crate::usage::types::UsageProviderKind::Claude,
            timestamp_ms: now_ms - 1_000,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: "s-alias".into(),
            project: None,
            totals: crate::usage::types::UsageTokenTotals {
                uncached_input_tokens: 1_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: crate::usage::types::UsageSpeed::Standard,
            dedupe_key: None,
        };
        let window = crate::usage::format::make_window(
            crate::usage::types::WindowPreset::Days7,
            now_ms,
            None,
            None,
            None,
        );
        let view = crate::usage::scanner::compute_view_data(
            &[rec],
            window,
            crate::usage::format::local_day_string(now_ms),
            &crate::usage::pricing::RateTable::built_in_fallback(),
            &std::collections::BTreeSet::new(),
            &std::collections::BTreeSet::new(),
            &mixed_settings.price_overrides,
            &mixed_settings.model_aliases,
            &mut crate::usage::project::ProjectRootResolver::pure(),
        );
        assert_eq!(view.merged.models.len(), 1);
        assert_eq!(view.merged.models[0].model, "claude-opus-4-6");

        let stale_mem_form = PriceDialogForm {
            model: TextEdit::new("peer-a"),
            alias_target: TextEdit::new("peer-b"),
            ..Default::default()
        };
        let (sm, sa, sp) = stale_mem_form.parse_submission_fields().unwrap();
        let mut fresh_disk_settings = crate::usage::settings::AppSettings::default();
        apply_price_dialog_submission(&mut fresh_disk_settings, None, &sm, sa, sp).unwrap();
        assert_eq!(
            fresh_disk_settings
                .model_aliases
                .get("peer-a")
                .map(String::as_str),
            Some("peer-b")
        );

        apply_price_dialog_submission(&mut settings, Some("M1"), "m1", None, Some(ov)).unwrap();
        assert!(settings.model_aliases.is_empty());
        assert!(settings.price_overrides.contains_key("m1"));
        settings
            .model_aliases
            .insert("peer-b".to_string(), "peer-a".to_string());
        assert!(
            apply_price_dialog_submission(
                &mut settings,
                None,
                "peer-a",
                Some("peer-b".to_string()),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn rename_editing_model_removes_old_alias_and_override() {
        let mut settings = crate::usage::settings::AppSettings::default();
        let ov = crate::usage::settings::ModelPriceOverride {
            input_per_million: 4.0,
            output_per_million: 12.0,
            cache_read_per_million: None,
            cache_write_per_million: None,
        };
        apply_price_dialog_submission(
            &mut settings,
            None,
            "old-model",
            Some("claude-opus-4-6".to_string()),
            Some(ov.clone()),
        )
        .unwrap();
        assert!(settings.model_aliases.contains_key("old-model"));
        assert!(settings.price_overrides.contains_key("old-model"));

        apply_price_dialog_submission(
            &mut settings,
            Some("old-model"),
            "new-model",
            Some("claude-sonnet-4-6".to_string()),
            Some(ov),
        )
        .unwrap();
        assert!(!settings.model_aliases.contains_key("old-model"));
        assert!(!settings.price_overrides.contains_key("old-model"));
        assert_eq!(
            settings.model_aliases.get("new-model").map(String::as_str),
            Some("claude-sonnet-4-6")
        );
        assert!(settings.price_overrides.contains_key("new-model"));

        let mut flip = crate::usage::settings::AppSettings::default();
        flip.model_aliases
            .insert("alias-a".to_string(), "alias-b".to_string());
        apply_price_dialog_submission(
            &mut flip,
            Some("alias-a"),
            "alias-b",
            Some("alias-a".to_string()),
            None,
        )
        .unwrap();
        assert!(!flip.model_aliases.contains_key("alias-a"));
        assert_eq!(
            flip.model_aliases.get("alias-b").map(String::as_str),
            Some("alias-a")
        );
    }
}
