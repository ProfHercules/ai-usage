use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use super::settings::{ModelPriceOverride, app_data_dir};
use super::types::{CategoryCost, UsageRecord, UsageSpeed, UsageTokenTotals};

const LITELLM_RAW_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
pub const RATES_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);

const FIRST_PARTY_PROVIDERS: &[&str] = &[
    "anthropic",
    "deepseek",
    "gemini",
    "meta",
    "mistral",
    "openai",
    "xai",
];

const UNPRICEABLE_MODELS: &[&str] = &[
    "<synthetic>",
    "synthetic",
    "opus",
    "sonnet",
    "haiku",
    "fable",
];

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TokenRates {
    pub input_cost_per_token: f64,
    pub output_cost_per_token: f64,
    pub cache_read_cost_per_token: f64,
    pub cache_creation_cost_per_token: f64,
    pub cache_creation_1h_cost_per_token: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeedRates {
    pub standard: TokenRates,
    pub fast: Option<TokenRates>,
    pub ultrafast: Option<TokenRates>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextTier {
    pub threshold_tokens: u64,
    pub rate: SpeedRates,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRate {
    pub speeds: SpeedRates,
    /// Sorted by descending threshold.
    pub context_tiers: Vec<ContextTier>,
}

#[derive(Debug, Clone, Default)]
pub struct RateTable {
    entries: HashMap<String, ModelRate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostSource {
    ProviderReported,
    ModelPriced,
    Unpriced,
}

#[derive(Debug, Clone, Copy)]
pub struct PricedUsage {
    pub cost_usd: f64,
    pub cost_source: CostSource,
    pub category_cost_usd: Option<CategoryCost>,
    pub speed_premium_usd: f64,
}

fn scale_rate_field(ov_std: f64, base_std: f64, base_val: f64) -> f64 {
    if (ov_std - base_std).abs() == 0.0 {
        return base_val;
    }
    if base_std > 0.0 {
        let scaled = ov_std * (base_val / base_std);
        if scaled.is_finite() && scaled >= 0.0 {
            return scaled;
        }
    }
    base_val.max(ov_std)
}

fn scale_inherited_field(new_anchor: f64, base_anchor: f64, base_val: f64, fallback: f64) -> f64 {
    if base_anchor > 0.0 {
        let scaled = new_anchor * (base_val / base_anchor);
        if scaled.is_finite() && scaled >= 0.0 {
            return scaled;
        }
    }
    fallback
}

fn scale_override_token_rates(
    base_std: TokenRates,
    base_target: TokenRates,
    ov_std: TokenRates,
) -> TokenRates {
    TokenRates {
        input_cost_per_token: scale_rate_field(
            ov_std.input_cost_per_token,
            base_std.input_cost_per_token,
            base_target.input_cost_per_token,
        ),
        output_cost_per_token: scale_rate_field(
            ov_std.output_cost_per_token,
            base_std.output_cost_per_token,
            base_target.output_cost_per_token,
        ),
        cache_read_cost_per_token: scale_rate_field(
            ov_std.cache_read_cost_per_token,
            base_std.cache_read_cost_per_token,
            base_target.cache_read_cost_per_token,
        ),
        cache_creation_cost_per_token: scale_rate_field(
            ov_std.cache_creation_cost_per_token,
            base_std.cache_creation_cost_per_token,
            base_target.cache_creation_cost_per_token,
        ),
        cache_creation_1h_cost_per_token: scale_rate_field(
            ov_std.cache_creation_1h_cost_per_token,
            base_std.cache_creation_1h_cost_per_token,
            base_target.cache_creation_1h_cost_per_token,
        ),
    }
}

impl RateTable {
    pub fn from_overrides(overrides: &BTreeMap<String, ModelPriceOverride>) -> Self {
        Self::from_overrides_with_base(overrides, &Self::default())
    }

    pub fn from_overrides_with_base(
        overrides: &BTreeMap<String, ModelPriceOverride>,
        base: &RateTable,
    ) -> Self {
        let mut entries = HashMap::new();
        for (model, prices) in overrides {
            let key = normalize_rate_key(model);
            if key.is_empty() || !prices.is_valid() {
                continue;
            }
            let ag_key = crate::usage::providers::antigravity::antigravity_rate_model(&key);
            let base_rate = base
                .lookup(&key)
                .or_else(|| base.lookup(&ag_key))
                .or_else(|| base.lookup(bare_model_name(&key)));
            let base_std = base_rate.map(|r| r.speeds.standard);
            let input_per_tok = prices.input_per_million / 1_000_000.0;
            let cache_read = match prices.cache_read_per_million {
                Some(v) => v / 1_000_000.0,
                None => base_std
                    .filter(|b| b.input_cost_per_token > 0.0)
                    .map(|b| input_per_tok * (b.cache_read_cost_per_token / b.input_cost_per_token))
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(input_per_tok),
            };
            let (cache_write, cache_write_1h) = match prices.cache_write_per_million {
                Some(v) => {
                    let rate = v / 1_000_000.0;
                    let rate_1h = base_std
                        .filter(|b| {
                            b.cache_creation_cost_per_token > 0.0
                                && b.cache_creation_1h_cost_per_token > 0.0
                        })
                        .map(|b| {
                            rate * (b.cache_creation_1h_cost_per_token
                                / b.cache_creation_cost_per_token)
                        })
                        .filter(|x| x.is_finite() && *x >= 0.0)
                        .unwrap_or(rate);
                    (rate, rate_1h)
                }
                None => base_std
                    .filter(|b| b.input_cost_per_token > 0.0)
                    .map(|b| {
                        let cw = input_per_tok
                            * (b.cache_creation_cost_per_token / b.input_cost_per_token);
                        let cw1h = input_per_tok
                            * (b.cache_creation_1h_cost_per_token / b.input_cost_per_token);
                        (
                            if cw.is_finite() && cw >= 0.0 {
                                cw
                            } else {
                                input_per_tok
                            },
                            if cw1h.is_finite() && cw1h >= 0.0 {
                                cw1h
                            } else {
                                input_per_tok
                            },
                        )
                    })
                    .unwrap_or((input_per_tok, input_per_tok)),
            };
            let standard = TokenRates {
                input_cost_per_token: input_per_tok,
                output_cost_per_token: prices.output_per_million / 1_000_000.0,
                cache_read_cost_per_token: cache_read,
                cache_creation_cost_per_token: cache_write,
                cache_creation_1h_cost_per_token: cache_write_1h,
            };
            let (fast, ultrafast, context_tiers) =
                match base_rate {
                    Some(br) => {
                        let b_std = br.speeds.standard;
                        let fast = br
                            .speeds
                            .fast
                            .map(|t| scale_override_token_rates(b_std, t, standard));
                        let ultrafast = br
                            .speeds
                            .ultrafast
                            .map(|t| scale_override_token_rates(b_std, t, standard));
                        let tiers =
                            br.context_tiers
                                .iter()
                                .map(|tier| ContextTier {
                                    threshold_tokens: tier.threshold_tokens,
                                    rate: SpeedRates {
                                        standard: scale_override_token_rates(
                                            b_std,
                                            tier.rate.standard,
                                            standard,
                                        ),
                                        fast: tier.rate.fast.map(|t| {
                                            scale_override_token_rates(b_std, t, standard)
                                        }),
                                        ultrafast: tier.rate.ultrafast.map(|t| {
                                            scale_override_token_rates(b_std, t, standard)
                                        }),
                                    },
                                })
                                .collect();
                        (fast, ultrafast, tiers)
                    }
                    None => (None, None, Vec::new()),
                };
            entries.insert(
                key,
                ModelRate {
                    speeds: SpeedRates {
                        standard,
                        fast,
                        ultrafast,
                    },
                    context_tiers,
                },
            );
        }
        Self { entries }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get_exact(&self, key: &str) -> Option<&ModelRate> {
        let normalized = normalize_rate_key(key);
        if normalized.is_empty() {
            return None;
        }
        self.entries
            .get(&normalized)
            .or_else(|| self.entries.get(strip_variant_suffix(&normalized)))
    }

    pub fn lookup(&self, model: &str) -> Option<&ModelRate> {
        let normalized = normalize_rate_key(model);
        let key = strip_variant_suffix(&normalized);
        let bare = bare_model_name(key);
        if bare.is_empty() || UNPRICEABLE_MODELS.contains(&bare) {
            return None;
        }
        self.entries.get(key)
    }

    /// Embedded baseline rates for popular models so first-launch offline mode still produces accurate estimates.
    pub fn built_in_fallback() -> Self {
        let mut entries = HashMap::new();
        #[allow(clippy::too_many_arguments)]
        fn insert_rate(
            entries: &mut HashMap<String, ModelRate>,
            names: &[&str],
            input: f64,
            output: f64,
            cache_read: f64,
            cache_write: f64,
            tier_200k: Option<(f64, f64, f64, f64)>,
            fast_mult: Option<f64>,
        ) {
            let standard = TokenRates {
                input_cost_per_token: input / 1_000_000.0,
                output_cost_per_token: output / 1_000_000.0,
                cache_read_cost_per_token: cache_read / 1_000_000.0,
                cache_creation_cost_per_token: cache_write / 1_000_000.0,
                cache_creation_1h_cost_per_token: (cache_write * 1.6) / 1_000_000.0,
            };
            let fast = fast_mult.and_then(|m| scale_token_rates(standard, m));
            let context_tiers = match tier_200k {
                Some((ti, to, tcr, tcw)) => {
                    let tier_std = TokenRates {
                        input_cost_per_token: ti / 1_000_000.0,
                        output_cost_per_token: to / 1_000_000.0,
                        cache_read_cost_per_token: tcr / 1_000_000.0,
                        cache_creation_cost_per_token: tcw / 1_000_000.0,
                        cache_creation_1h_cost_per_token: (tcw * 1.6) / 1_000_000.0,
                    };
                    let tier_fast = fast_mult.and_then(|m| scale_token_rates(tier_std, m));
                    vec![ContextTier {
                        threshold_tokens: 200_000,
                        rate: SpeedRates {
                            standard: tier_std,
                            fast: tier_fast,
                            ultrafast: None,
                        },
                    }]
                }
                None => Vec::new(),
            };
            let rate = ModelRate {
                speeds: SpeedRates {
                    standard,
                    fast,
                    ultrafast: None,
                },
                context_tiers,
            };
            for &name in names {
                entries.insert(name.to_string(), rate.clone());
            }
        }

        insert_rate(
            &mut entries,
            &["claude-opus-4-6"],
            5.0,
            25.0,
            0.5,
            6.25,
            Some((10.0, 37.5, 1.0, 12.5)),
            Some(6.0),
        );
        insert_rate(
            &mut entries,
            &[
                "claude-opus-4-5",
                "claude-opus-4-5-20251101",
                "claude-opus-5-5",
            ],
            5.0,
            25.0,
            0.5,
            6.25,
            None,
            None,
        );
        insert_rate(
            &mut entries,
            &[
                "claude-opus-4",
                "claude-opus-4-1",
                "claude-opus-4-20250514",
                "claude-opus-4-1-20250805",
            ],
            15.0,
            75.0,
            1.5,
            18.75,
            None,
            None,
        );
        insert_rate(
            &mut entries,
            &[
                "claude-sonnet-4-6",
                "claude-sonnet-4-5",
                "claude-sonnet-4-5-20250929",
                "claude-sonnet-4",
                "claude-sonnet-4-20250514",
            ],
            3.0,
            15.0,
            0.3,
            3.75,
            Some((6.0, 22.5, 0.6, 7.5)),
            None,
        );
        insert_rate(
            &mut entries,
            &[
                "claude-3-7-sonnet-20250219",
                "claude-3-5-sonnet-20241022",
                "claude-sonnet-5-5",
            ],
            3.0,
            15.0,
            0.3,
            3.75,
            None,
            None,
        );
        insert_rate(
            &mut entries,
            &["claude-haiku-4-5", "claude-haiku-4-5-20251001"],
            1.0,
            5.0,
            0.1,
            1.25,
            None,
            None,
        );
        insert_rate(
            &mut entries,
            &["claude-3-5-haiku-20241022"],
            0.8,
            4.0,
            0.08,
            1.0,
            None,
            None,
        );

        // OpenAI / Codex models
        insert_rate(
            &mut entries,
            &[
                "gpt-5",
                "gpt-5-codex",
                "gpt-5.1",
                "gpt-5.1-codex",
                "gpt-5.2",
                "gpt-5.2-codex",
                "gpt-5.3-codex",
                "gpt-5.4",
            ],
            1.25,
            10.0,
            0.125,
            1.25,
            None,
            None,
        );
        insert_rate(
            &mut entries,
            &["gpt-5-mini", "gpt-5.1-codex-mini"],
            0.25,
            2.0,
            0.025,
            0.25,
            None,
            None,
        );
        insert_rate(
            &mut entries,
            &["gpt-5-nano"],
            0.05,
            0.4,
            0.005,
            0.05,
            None,
            None,
        );
        insert_rate(&mut entries, &["gpt-4.1"], 2.0, 8.0, 0.5, 2.0, None, None);
        insert_rate(
            &mut entries,
            &["gpt-4.1-mini"],
            0.4,
            1.6,
            0.1,
            0.4,
            None,
            None,
        );
        insert_rate(&mut entries, &["gpt-4o"], 2.5, 10.0, 1.25, 2.5, None, None);
        insert_rate(
            &mut entries,
            &["o3", "o3-2025-04-16"],
            2.0,
            8.0,
            0.5,
            2.0,
            None,
            None,
        );
        insert_rate(
            &mut entries,
            &["o4-mini", "o4-mini-2025-04-16"],
            1.1,
            4.4,
            0.275,
            1.1,
            None,
            None,
        );

        // Google Gemini models
        insert_rate(
            &mut entries,
            &[
                "gemini-2.5-pro",
                "gemini-3-pro-preview",
                "gemini-3.1-pro",
                "gemini-3.1-pro-preview",
            ],
            1.25,
            10.0,
            0.125,
            1.25,
            Some((2.5, 15.0, 0.25, 2.5)),
            None,
        );
        insert_rate(
            &mut entries,
            &[
                "gemini-2.5-flash",
                "gemini-2.5-flash-thinking",
                "gemini-3-flash-preview",
                "gemini-3.5-flash",
            ],
            0.3,
            2.5,
            0.03,
            0.3,
            None,
            None,
        );
        insert_rate(
            &mut entries,
            &["gemini-2.5-flash-lite", "gemini-3.1-flash-lite"],
            0.1,
            0.4,
            0.01,
            0.1,
            None,
            None,
        );

        // xAI Grok models
        insert_rate(
            &mut entries,
            &["grok-code-fast-1"],
            0.2,
            1.5,
            0.02,
            0.2,
            None,
            None,
        );
        insert_rate(
            &mut entries,
            &["grok-4", "grok-4-0709"],
            3.0,
            15.0,
            0.75,
            3.0,
            None,
            None,
        );

        Self { entries }
    }

    pub fn merge_fallback(mut self, fallback: RateTable) -> Self {
        for (k, fb) in fallback.entries {
            match self.entries.entry(k) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(fb);
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    let dst = slot.get_mut();
                    let dst_base_std = dst.speeds.standard;
                    if dst.speeds.fast.is_none()
                        && let Some(fb_fast) = fb.speeds.fast
                    {
                        dst.speeds.fast = Some(scale_override_token_rates(
                            fb.speeds.standard,
                            fb_fast,
                            dst_base_std,
                        ));
                    }
                    if dst.speeds.ultrafast.is_none()
                        && let Some(fb_uf) = fb.speeds.ultrafast
                    {
                        dst.speeds.ultrafast = Some(scale_override_token_rates(
                            fb.speeds.standard,
                            fb_uf,
                            dst_base_std,
                        ));
                    }

                    for tier in &mut dst.context_tiers {
                        if tier.rate.fast.is_none()
                            && let Some(fb_fast) = fb.speeds.fast
                        {
                            let (fb_t_std, fb_t_fast) = fb
                                .context_tiers
                                .iter()
                                .find(|t| t.threshold_tokens == tier.threshold_tokens)
                                .and_then(|t| t.rate.fast.map(|f| (t.rate.standard, f)))
                                .unwrap_or((fb.speeds.standard, fb_fast));
                            tier.rate.fast = Some(scale_override_token_rates(
                                fb_t_std,
                                fb_t_fast,
                                tier.rate.standard,
                            ));
                        }
                        if tier.rate.ultrafast.is_none()
                            && let Some(fb_uf) = fb.speeds.ultrafast
                        {
                            let (fb_t_std, fb_t_uf) = fb
                                .context_tiers
                                .iter()
                                .find(|t| t.threshold_tokens == tier.threshold_tokens)
                                .and_then(|t| t.rate.ultrafast.map(|f| (t.rate.standard, f)))
                                .unwrap_or((fb.speeds.standard, fb_uf));
                            tier.rate.ultrafast = Some(scale_override_token_rates(
                                fb_t_std,
                                fb_t_uf,
                                tier.rate.standard,
                            ));
                        }
                    }

                    let mut added_tier = false;
                    for fb_tier in &fb.context_tiers {
                        if dst
                            .context_tiers
                            .iter()
                            .any(|t| t.threshold_tokens == fb_tier.threshold_tokens)
                        {
                            continue;
                        }
                        let tier_std = scale_override_token_rates(
                            fb.speeds.standard,
                            fb_tier.rate.standard,
                            dst_base_std,
                        );
                        let tier_fast = dst
                            .speeds
                            .fast
                            .map(|df| scale_override_token_rates(dst_base_std, df, tier_std))
                            .or_else(|| {
                                fb_tier.rate.fast.map(|f| {
                                    scale_override_token_rates(fb_tier.rate.standard, f, tier_std)
                                })
                            });
                        let tier_uf = dst
                            .speeds
                            .ultrafast
                            .map(|du| scale_override_token_rates(dst_base_std, du, tier_std))
                            .or_else(|| {
                                fb_tier.rate.ultrafast.map(|u| {
                                    scale_override_token_rates(fb_tier.rate.standard, u, tier_std)
                                })
                            });
                        dst.context_tiers.push(ContextTier {
                            threshold_tokens: fb_tier.threshold_tokens,
                            rate: SpeedRates {
                                standard: tier_std,
                                fast: tier_fast,
                                ultrafast: tier_uf,
                            },
                        });
                        added_tier = true;
                    }
                    if added_tier {
                        dst.context_tiers
                            .sort_by_key(|a| std::cmp::Reverse(a.threshold_tokens));
                    }
                }
            }
        }
        self
    }

    pub fn parse_litellm_json(doc: &Value) -> Self {
        let mut table = HashMap::<String, ModelRate>::new();
        let Some(obj) = doc.as_object() else {
            return Self { entries: table };
        };

        for (name, raw) in obj {
            let Some(entry) = raw.as_object() else {
                continue;
            };
            let Some(standard) = read_token_rates(entry, "", None, None) else {
                continue;
            };
            let key = normalize_rate_key(name);
            if key.is_empty() {
                continue;
            }
            let speeds = read_speed_rates(entry, standard, "", None, None);
            let context_tiers = read_context_tiers(entry, &speeds);
            table.insert(
                key,
                ModelRate {
                    speeds,
                    context_tiers,
                },
            );
        }

        let mut alias_candidates = HashMap::<String, (Option<ModelRate>, bool)>::new();
        for (key, rate) in &table {
            let slash = key.find('/');
            let alias = bedrock_base_model_name(bare_model_name(key));
            if alias.is_empty() || alias == key.as_str() || table.contains_key(alias) {
                continue;
            }
            let first_party = slash
                .map(|idx| FIRST_PARTY_PROVIDERS.contains(&&key[..idx]))
                .unwrap_or(false);
            match alias_candidates.get_mut(alias) {
                None => {
                    alias_candidates.insert(alias.to_string(), (Some(rate.clone()), first_party));
                }
                Some((held_rate, held_first)) => {
                    if first_party && !*held_first {
                        *held_rate = Some(rate.clone());
                        *held_first = true;
                    } else if let Some(existing) = held_rate.as_ref()
                        && first_party == *held_first
                    {
                        *held_rate = merge_alias_rate(existing, rate);
                    }
                }
            }
        }
        for (alias, (rate, _)) in alias_candidates {
            if let Some(rate) = rate {
                table.insert(alias, rate);
            }
        }

        Self { entries: table }
    }
}

fn finite_num(map: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    map.get(key)
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn read_token_rates(
    entry: &serde_json::Map<String, Value>,
    suffix: &str,
    standard: Option<TokenRates>,
    output_fallback: Option<f64>,
) -> Option<TokenRates> {
    let input = finite_num(entry, &format!("input_cost_per_token{suffix}"))?;
    let output =
        finite_num(entry, &format!("output_cost_per_token{suffix}")).or(output_fallback)?;

    let cache_rate = |name: &str, field: fn(TokenRates) -> f64, fallback: f64| -> f64 {
        if let Some(v) = finite_num(entry, &format!("{name}{suffix}")) {
            return v;
        }
        if let Some(std_rate) = standard {
            return scale_inherited_field(
                input,
                std_rate.input_cost_per_token,
                field(std_rate),
                fallback,
            );
        }
        fallback
    };

    let cache_creation = cache_rate(
        "cache_creation_input_token_cost",
        |r| r.cache_creation_cost_per_token,
        input,
    );
    let cache_read = cache_rate(
        "cache_read_input_token_cost",
        |r| r.cache_read_cost_per_token,
        input,
    );
    let cache_creation_1h = cache_rate(
        "cache_creation_input_token_cost_above_1hr",
        |r| r.cache_creation_1h_cost_per_token,
        cache_creation,
    );

    Some(TokenRates {
        input_cost_per_token: input,
        output_cost_per_token: output,
        cache_read_cost_per_token: cache_read,
        cache_creation_cost_per_token: cache_creation,
        cache_creation_1h_cost_per_token: cache_creation_1h,
    })
}

fn scale_token_rates(rates: TokenRates, multiple: f64) -> Option<TokenRates> {
    let mul = |v: f64| -> Option<f64> {
        let p = v * multiple;
        (p.is_finite() && p >= 0.0).then_some(p)
    };
    Some(TokenRates {
        input_cost_per_token: mul(rates.input_cost_per_token)?,
        output_cost_per_token: mul(rates.output_cost_per_token)?,
        cache_read_cost_per_token: mul(rates.cache_read_cost_per_token)?,
        cache_creation_cost_per_token: mul(rates.cache_creation_cost_per_token)?,
        cache_creation_1h_cost_per_token: mul(rates.cache_creation_1h_cost_per_token)?,
    })
}

fn fast_multiplier(entry: &serde_json::Map<String, Value>) -> Option<f64> {
    let specific = entry.get("provider_specific_entry")?.as_object()?;
    let fast = finite_num(specific, "fast")?;
    (fast > 0.0).then_some(fast)
}

fn read_tiered_token_rates(
    entry: &serde_json::Map<String, Value>,
    suffix: &str,
    base: TokenRates,
) -> Option<TokenRates> {
    let explicit_input = finite_num(entry, &format!("input_cost_per_token{suffix}"));
    let explicit_output = finite_num(entry, &format!("output_cost_per_token{suffix}"));
    let explicit_cw = finite_num(entry, &format!("cache_creation_input_token_cost{suffix}"));
    let explicit_cr = finite_num(entry, &format!("cache_read_input_token_cost{suffix}"));
    let explicit_cw1h = finite_num(
        entry,
        &format!("cache_creation_input_token_cost_above_1hr{suffix}"),
    );
    if explicit_input.is_none()
        && explicit_output.is_none()
        && explicit_cw.is_none()
        && explicit_cr.is_none()
        && explicit_cw1h.is_none()
    {
        return None;
    }

    let input = explicit_input.unwrap_or(base.input_cost_per_token);
    let output = explicit_output.unwrap_or(base.output_cost_per_token);
    let scale_or_inherit = |explicit: Option<f64>, base_val: f64| -> f64 {
        if let Some(v) = explicit {
            return v;
        }
        if explicit_input.is_some() {
            return scale_inherited_field(input, base.input_cost_per_token, base_val, base_val);
        }
        base_val
    };
    let cache_creation = scale_or_inherit(explicit_cw, base.cache_creation_cost_per_token);
    let cache_read = scale_or_inherit(explicit_cr, base.cache_read_cost_per_token);
    let cache_creation_1h = if let Some(v) = explicit_cw1h {
        v
    } else if explicit_cw.is_some() {
        scale_inherited_field(
            cache_creation,
            base.cache_creation_cost_per_token,
            base.cache_creation_1h_cost_per_token,
            cache_creation,
        )
    } else if explicit_input.is_some() {
        scale_inherited_field(
            input,
            base.input_cost_per_token,
            base.cache_creation_1h_cost_per_token,
            base.cache_creation_1h_cost_per_token,
        )
    } else {
        base.cache_creation_1h_cost_per_token
    };

    Some(TokenRates {
        input_cost_per_token: input,
        output_cost_per_token: output,
        cache_read_cost_per_token: cache_read,
        cache_creation_cost_per_token: cache_creation,
        cache_creation_1h_cost_per_token: cache_creation_1h,
    })
}

fn read_speed_rates(
    entry: &serde_json::Map<String, Value>,
    standard: TokenRates,
    suffix: &str,
    fast_base: Option<TokenRates>,
    ultrafast_base: Option<TokenRates>,
) -> SpeedRates {
    let fast = match fast_multiplier(entry) {
        Some(mult) => scale_token_rates(standard, mult),
        None => {
            if suffix.is_empty() {
                read_token_rates(entry, "_priority", Some(standard), None)
            } else {
                read_tiered_token_rates(
                    entry,
                    &format!("{suffix}_priority"),
                    fast_base.unwrap_or(standard),
                )
            }
        }
    };
    let ultrafast = if suffix.is_empty() {
        read_token_rates(entry, "_ultrafast", Some(standard), None)
    } else {
        read_tiered_token_rates(
            entry,
            &format!("{suffix}_ultrafast"),
            ultrafast_base.unwrap_or(standard),
        )
    };
    SpeedRates {
        standard,
        fast,
        ultrafast,
    }
}

fn parse_context_threshold_k(key: &str) -> Option<u64> {
    let rest = key
        .strip_prefix("input_cost_per_token_above_")
        .or_else(|| key.strip_prefix("output_cost_per_token_above_"))
        .or_else(|| key.strip_prefix("cache_creation_input_token_cost_above_1hr_above_"))
        .or_else(|| key.strip_prefix("cache_creation_input_token_cost_above_"))
        .or_else(|| key.strip_prefix("cache_read_input_token_cost_above_"))?;
    let rest = rest
        .strip_suffix("_priority")
        .or_else(|| rest.strip_suffix("_ultrafast"))
        .unwrap_or(rest);
    let digits = rest.strip_suffix("k_tokens")?;
    if digits.is_empty() || digits.len() > 7 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|&k| k > 0)
}

fn read_context_tiers(
    entry: &serde_json::Map<String, Value>,
    base_speeds: &SpeedRates,
) -> Vec<ContextTier> {
    let mut thresholds: Vec<u64> = entry
        .iter()
        .filter(|(_, v)| v.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0))
        .filter_map(|(key, _)| parse_context_threshold_k(key))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    thresholds.sort_unstable();
    let mut prev_standard = base_speeds.standard;
    let mut prev_fast = base_speeds.fast;
    let mut prev_ultrafast = base_speeds.ultrafast;
    let mut tiers: Vec<ContextTier> = thresholds
        .into_iter()
        .map(|k| {
            let suffix = format!("_above_{k}k_tokens");
            let standard =
                read_tiered_token_rates(entry, &suffix, prev_standard).unwrap_or(prev_standard);
            let inherit_speed = |prev_sp: Option<TokenRates>, base_sp: Option<TokenRates>| {
                if standard != prev_standard {
                    prev_sp
                        .map(|p| scale_override_token_rates(prev_standard, p, standard))
                        .or_else(|| {
                            base_sp.map(|b| {
                                scale_override_token_rates(base_speeds.standard, b, standard)
                            })
                        })
                } else {
                    prev_sp.or_else(|| {
                        base_sp
                            .map(|b| scale_override_token_rates(base_speeds.standard, b, standard))
                    })
                }
            };
            let fast_base = inherit_speed(prev_fast, base_speeds.fast);
            let ultrafast_base = inherit_speed(prev_ultrafast, base_speeds.ultrafast);
            let mut rate = read_speed_rates(entry, standard, &suffix, fast_base, ultrafast_base);
            rate.fast = rate.fast.or(fast_base);
            rate.ultrafast = rate.ultrafast.or(ultrafast_base);
            prev_standard = standard;
            prev_fast = rate.fast;
            prev_ultrafast = rate.ultrafast;
            ContextTier {
                threshold_tokens: k * 1_000,
                rate,
            }
        })
        .collect();
    tiers.reverse();
    tiers
}

fn merge_speed_rates(a: &SpeedRates, b: &SpeedRates) -> Option<SpeedRates> {
    if a.standard != b.standard {
        return None;
    }
    let fast = match (a.fast, b.fast) {
        (Some(x), Some(y)) if x != y => return None,
        (x, y) => x.or(y),
    };
    let ultrafast = match (a.ultrafast, b.ultrafast) {
        (Some(x), Some(y)) if x != y => return None,
        (x, y) => x.or(y),
    };
    Some(SpeedRates {
        standard: a.standard,
        fast,
        ultrafast,
    })
}

fn merge_context_tiers(a: &[ContextTier], b: &[ContextTier]) -> Option<Vec<ContextTier>> {
    if a.is_empty() {
        return Some(b.to_vec());
    }
    if b.is_empty() {
        return Some(a.to_vec());
    }
    if a.len() != b.len() {
        return None;
    }
    let mut merged = Vec::with_capacity(a.len());
    for (ta, tb) in a.iter().zip(b.iter()) {
        if ta.threshold_tokens != tb.threshold_tokens {
            return None;
        }
        let rate = merge_speed_rates(&ta.rate, &tb.rate)?;
        merged.push(ContextTier {
            threshold_tokens: ta.threshold_tokens,
            rate,
        });
    }
    Some(merged)
}

fn merge_alias_rate(a: &ModelRate, b: &ModelRate) -> Option<ModelRate> {
    Some(ModelRate {
        speeds: merge_speed_rates(&a.speeds, &b.speeds)?,
        context_tiers: merge_context_tiers(&a.context_tiers, &b.context_tiers)?,
    })
}

fn normalize_rate_key(model: &str) -> String {
    model.trim().to_ascii_lowercase()
}

fn bare_model_name(key: &str) -> &str {
    match key.rfind('/') {
        Some(idx) => &key[idx + 1..],
        None => key,
    }
}

fn bedrock_base_model_name(key: &str) -> &str {
    key.strip_prefix("anthropic.").unwrap_or(key)
}

fn strip_variant_suffix(key: &str) -> &str {
    match key.find('[') {
        Some(idx) => &key[..idx],
        None => key,
    }
}

fn rates_at_prompt(rate: &ModelRate, speed: UsageSpeed, prompt: u64) -> TokenRates {
    let tier = rate
        .context_tiers
        .iter()
        .find(|t| prompt > t.threshold_tokens)
        .map(|t| &t.rate);
    match speed {
        UsageSpeed::Standard => tier.map_or(rate.speeds.standard, |t| t.standard),
        UsageSpeed::Fast => match tier {
            Some(t) => t.fast.unwrap_or_else(|| {
                rate.speeds.fast.map_or(t.standard, |base_fast| {
                    scale_override_token_rates(rate.speeds.standard, base_fast, t.standard)
                })
            }),
            None => rate.speeds.fast.unwrap_or(rate.speeds.standard),
        },
        UsageSpeed::Ultrafast => match tier {
            Some(t) => t.ultrafast.unwrap_or_else(|| {
                rate.speeds.ultrafast.map_or(t.standard, |base_ultra| {
                    scale_override_token_rates(rate.speeds.standard, base_ultra, t.standard)
                })
            }),
            None => rate.speeds.ultrafast.unwrap_or(rate.speeds.standard),
        },
    }
}

fn sum_categories(cost: CategoryCost) -> f64 {
    cost.input + cost.cache_read + cost.cache_write + cost.output
}

pub(crate) fn resolve_effective_rate<'a>(
    table: &'a RateTable,
    model: &str,
    rate_model: Option<&str>,
    raw_model: Option<&str>,
    overrides: Option<&'a RateTable>,
) -> (Option<&'a ModelRate>, bool) {
    if let Some(o) = overrides
        && let Some(rate) = raw_model
            .and_then(|m| o.get_exact(m))
            .or_else(|| o.get_exact(model))
    {
        return (Some(rate), true);
    }
    let rate = rate_model
        .and_then(|rm| table.lookup(rm))
        .or_else(|| table.lookup(model));
    (rate, false)
}

pub const MAX_REPORTED_COST_USD: f64 = 1e12;

pub(crate) fn price_and_savings_with_rate(
    rate: Option<&ModelRate>,
    is_override: bool,
    totals: UsageTokenTotals,
    cache_creation_1h_tokens: u64,
    reported_cost_usd: Option<f64>,
    speed: UsageSpeed,
) -> (PricedUsage, f64) {
    price_and_savings_with_prompt_and_rate(
        rate,
        is_override,
        totals,
        totals.prompt_tokens(),
        cache_creation_1h_tokens,
        reported_cost_usd,
        speed,
    )
}

pub(crate) fn price_and_savings_with_prompt_and_rate(
    rate: Option<&ModelRate>,
    is_override: bool,
    totals: UsageTokenTotals,
    prompt_tokens_for_tier: u64,
    cache_creation_1h_tokens: u64,
    reported_cost_usd: Option<f64>,
    speed: UsageSpeed,
) -> (PricedUsage, f64) {
    let reported = if !is_override {
        reported_cost_usd.filter(|v| v.is_finite() && (0.0..=MAX_REPORTED_COST_USD).contains(v))
    } else {
        None
    };

    let unsplit = |cost_usd: f64, cost_source: CostSource| PricedUsage {
        cost_usd,
        cost_source,
        category_cost_usd: None,
        speed_premium_usd: 0.0,
    };

    let Some(rate) = rate else {
        let priced = match reported {
            Some(c) => unsplit(c, CostSource::ProviderReported),
            None => unsplit(0.0, CostSource::Unpriced),
        };
        return (priced, 0.0);
    };

    let active_rates = rates_at_prompt(rate, speed, prompt_tokens_for_tier);
    let raw_savings = totals.cached_input_tokens as f64
        * (active_rates.input_cost_per_token - active_rates.cache_read_cost_per_token).max(0.0);
    let savings = if raw_savings.is_finite() {
        raw_savings
    } else {
        0.0
    };

    let scale_savings = |s: f64| -> f64 {
        if reported.is_none() {
            return savings;
        }
        if !s.is_finite() || s <= 0.0 {
            return 0.0;
        }
        let scaled = savings * s;
        if scaled.is_finite() { scaled } else { 0.0 }
    };

    let list_cost = cost_by_category_parts(totals, cache_creation_1h_tokens, active_rates);
    let list_cost_usd = sum_categories(list_cost);
    if !list_cost_usd.is_finite() {
        let priced = match reported {
            Some(c) => unsplit(c, CostSource::ProviderReported),
            None => unsplit(0.0, CostSource::Unpriced),
        };
        return (priced, if reported.is_some() { 0.0 } else { savings });
    }
    if let Some(rep) = reported
        && list_cost_usd <= 0.0
    {
        return (unsplit(rep, CostSource::ProviderReported), 0.0);
    }

    let premium_usd = if speed == UsageSpeed::Standard {
        0.0
    } else {
        let std_cost = sum_categories(cost_by_category_parts(
            totals,
            cache_creation_1h_tokens,
            rates_at_prompt(rate, UsageSpeed::Standard, prompt_tokens_for_tier),
        ));
        let diff = (list_cost_usd - std_cost).max(0.0);
        if diff.is_finite() { diff } else { 0.0 }
    };

    let scale = match reported {
        Some(rep) => rep / list_cost_usd,
        None => 1.0,
    };
    if !scale.is_finite() {
        return (
            unsplit(reported.unwrap_or(0.0), CostSource::ProviderReported),
            0.0,
        );
    }
    let scaled_savings = scale_savings(scale);
    let scaled_cat = CategoryCost {
        input: list_cost.input * scale,
        cache_read: list_cost.cache_read * scale,
        cache_write: list_cost.cache_write * scale,
        output: list_cost.output * scale,
        unsplit: 0.0,
    };
    let scaled_premium = premium_usd * scale;
    if !scaled_cat.input.is_finite()
        || !scaled_cat.cache_read.is_finite()
        || !scaled_cat.cache_write.is_finite()
        || !scaled_cat.output.is_finite()
        || !scaled_premium.is_finite()
    {
        return (
            unsplit(
                reported.unwrap_or(list_cost_usd),
                if reported.is_some() {
                    CostSource::ProviderReported
                } else {
                    CostSource::ModelPriced
                },
            ),
            scaled_savings,
        );
    }

    (
        PricedUsage {
            cost_usd: reported.unwrap_or(list_cost_usd),
            cost_source: if reported.is_some() {
                CostSource::ProviderReported
            } else {
                CostSource::ModelPriced
            },
            category_cost_usd: Some(scaled_cat),
            speed_premium_usd: scaled_premium,
        },
        scaled_savings,
    )
}

fn cost_by_category_parts(
    t: UsageTokenTotals,
    cache_creation_1h_tokens: u64,
    rates: TokenRates,
) -> CategoryCost {
    let one_hour = cache_creation_1h_tokens.min(t.cache_creation_tokens);
    CategoryCost {
        input: t.uncached_input_tokens as f64 * rates.input_cost_per_token,
        cache_read: t.cached_input_tokens as f64 * rates.cache_read_cost_per_token,
        cache_write: (t.cache_creation_tokens - one_hour) as f64
            * rates.cache_creation_cost_per_token
            + one_hour as f64 * rates.cache_creation_1h_cost_per_token,
        output: t.output_tokens as f64 * rates.output_cost_per_token,
        unsplit: 0.0,
    }
}

pub fn price_usage(
    table: &RateTable,
    record: &UsageRecord,
    overrides: Option<&RateTable>,
) -> PricedUsage {
    price_usage_with_raw_model(table, record, None, overrides)
}

pub fn price_usage_with_raw_model(
    table: &RateTable,
    record: &UsageRecord,
    raw_model: Option<&str>,
    overrides: Option<&RateTable>,
) -> PricedUsage {
    let (rate, is_override) = resolve_effective_rate(
        table,
        &record.model,
        record.rate_model.as_deref(),
        raw_model,
        overrides,
    );
    price_and_savings_with_rate(
        rate,
        is_override,
        record.totals,
        record.cache_creation_1h_tokens,
        record.reported_cost_usd,
        record.speed,
    )
    .0
}

pub fn cache_savings_usd(
    table: &RateTable,
    record: &UsageRecord,
    overrides: Option<&RateTable>,
) -> f64 {
    cache_savings_usd_with_raw_model(table, record, None, overrides)
}

pub fn cache_savings_usd_with_raw_model(
    table: &RateTable,
    record: &UsageRecord,
    raw_model: Option<&str>,
    overrides: Option<&RateTable>,
) -> f64 {
    let (rate, is_override) = resolve_effective_rate(
        table,
        &record.model,
        record.rate_model.as_deref(),
        raw_model,
        overrides,
    );
    price_and_savings_with_rate(
        rate,
        is_override,
        record.totals,
        record.cache_creation_1h_tokens,
        record.reported_cost_usd,
        record.speed,
    )
    .1
}

pub fn rates_cache_path() -> PathBuf {
    app_data_dir().join("usage-model-rates.json")
}

fn rates_stamp_from_meta(meta: &fs::Metadata) -> Option<(i64, u64)> {
    let unix_ms = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .min(i64::MAX as u128) as i64;
    Some((unix_ms, meta.len()))
}

fn sync_parent_dir(path: &std::path::Path) {
    if let Some(parent) = path.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
}

pub fn load_cached_rates() -> (RateTable, Option<i64>) {
    let (table, fresh_ms, _) = load_cached_rates_with_stamp();
    (table, fresh_ms)
}

pub fn load_cached_rates_with_stamp() -> (RateTable, Option<i64>, Option<(i64, u64)>) {
    load_cached_rates_from(&rates_cache_path())
}

fn load_cached_rates_from(path: &std::path::Path) -> (RateTable, Option<i64>, Option<(i64, u64)>) {
    let Ok(mut file) = fs::File::open(path) else {
        return (RateTable::built_in_fallback(), None, None);
    };
    let meta = file.metadata().ok();
    let disk_stamp = meta.as_ref().and_then(rates_stamp_from_meta);
    let fresh_mtime_ms = meta.and_then(|m| m.modified().ok()).and_then(|t| {
        let age = SystemTime::now().duration_since(t).ok()?;
        if age >= RATES_CACHE_TTL {
            return None;
        }
        let unix_ms = t
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis()
            .min(i64::MAX as u128) as i64;
        Some(unix_ms)
    });

    let mut raw = String::new();
    if std::io::Read::read_to_string(&mut file, &mut raw).is_ok()
        && let Ok(json) = serde_json::from_str::<Value>(&raw)
    {
        let parsed = RateTable::parse_litellm_json(&json);
        if !parsed.is_empty() {
            return (
                parsed.merge_fallback(RateTable::built_in_fallback()),
                fresh_mtime_ms,
                disk_stamp,
            );
        }
    }
    (RateTable::built_in_fallback(), None, None)
}

pub fn fetch_remote_rates() -> Option<(RateTable, Option<(i64, u64)>)> {
    let resp = ureq::get(LITELLM_RAW_URL)
        .timeout(Duration::from_secs(12))
        .call()
        .ok()?;
    let body = resp.into_string().ok()?;
    let json: Value = serde_json::from_str(&body).ok()?;
    let parsed = RateTable::parse_litellm_json(&json);
    if parsed.len() < 10 {
        return None;
    }
    let path = rates_cache_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
    let wrote_stamp = fs::File::create(&tmp).and_then(|mut f| {
        use std::io::Write;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        Ok(f.metadata().ok().as_ref().and_then(rates_stamp_from_meta))
    });
    let published_stamp = match wrote_stamp {
        Ok(stamp) => {
            if fs::rename(&tmp, &path).is_err() {
                let _ = fs::remove_file(&tmp);
                None
            } else {
                sync_parent_dir(&path);
                stamp
            }
        }
        Err(_) => {
            let _ = fs::remove_file(&tmp);
            None
        }
    };
    Some((
        parsed.merge_fallback(RateTable::built_in_fallback()),
        published_stamp,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::types::UsageProviderKind;
    use serde_json::json;

    #[test]
    fn parses_litellm_tiers_and_speeds() {
        let doc = json!({
            "anthropic/claude-sonnet-4-5": {
                "input_cost_per_token": 0.000003,
                "output_cost_per_token": 0.000015,
                "cache_read_input_token_cost": 0.0000003,
                "cache_creation_input_token_cost": 0.00000375,
                "cache_creation_input_token_cost_above_1hr": 0.000006,
                "input_cost_per_token_above_200k_tokens": 0.000006,
                "output_cost_per_token_above_200k_tokens": 0.0000225,
                "provider_specific_entry": { "fast": 6.0 }
            }
        });
        let table = RateTable::parse_litellm_json(&doc);
        assert!(table.lookup("claude-sonnet-4-5").is_some());
        assert!(table.lookup("claude-sonnet-4-5[1m]").is_some());
        assert!(table.lookup("<synthetic>").is_none());

        let record = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: 1_700_000_000_000,
            model: "claude-sonnet-4-5".into(),
            rate_model: None,
            session_id: "s1".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_000,
                cached_input_tokens: 10_000,
                cache_creation_tokens: 500,
                output_tokens: 200,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 200,
            reported_cost_usd: None,
            speed: UsageSpeed::Fast,
            dedupe_key: None,
        };
        let priced = price_usage(&table, &record, None);
        assert_eq!(priced.cost_source, CostSource::ModelPriced);
        assert!(priced.speed_premium_usd > 0.0);
        // Fast multiplier = 6x -> premium should be 5/6 of total
        assert!((priced.speed_premium_usd / priced.cost_usd - 5.0 / 6.0).abs() < 1e-6);
    }

    #[test]
    fn custom_override_beats_reported_cost() {
        let table = RateTable::built_in_fallback();
        let mut overrides_map = BTreeMap::new();
        overrides_map.insert(
            "custom-model".into(),
            ModelPriceOverride {
                input_per_million: 10.0,
                output_per_million: 20.0,
                cache_read_per_million: Some(1.0),
                cache_write_per_million: Some(12.5),
            },
        );
        let overrides = RateTable::from_overrides(&overrides_map);
        let rec = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: 1_700_000_000_000,
            model: "custom-model".into(),
            rate_model: None,
            session_id: "s".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_000_000,
                cached_input_tokens: 1_000_000,
                cache_creation_tokens: 0,
                output_tokens: 1_000_000,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(0.01),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };
        let priced = price_usage(&table, &rec, Some(&overrides));
        assert_eq!(priced.cost_source, CostSource::ModelPriced);
        assert!((priced.cost_usd - 31.0).abs() < 1e-9);
    }

    #[test]
    fn overrides_normalize_case_variants_reject_negatives_and_clamp_savings() {
        let doc = json!({
            "bedrock/anthropic.claude-test-1": {
                "input_cost_per_token": 0.000004,
                "output_cost_per_token": 0.000016,
                "cache_read_input_token_cost": 0.0000004
            },
            "bad-negative": {
                "input_cost_per_token": -0.000001,
                "output_cost_per_token": 0.000005
            }
        });
        let table = RateTable::parse_litellm_json(&doc);
        assert!(table.lookup("claude-test-1").is_some());
        assert!(table.lookup("bad-negative").is_none());

        let mut overrides_map = BTreeMap::new();
        overrides_map.insert(
            "  My-Model ".into(),
            ModelPriceOverride {
                input_per_million: 2.0,
                output_per_million: 10.0,
                cache_read_per_million: Some(5.0),
                cache_write_per_million: None,
            },
        );
        overrides_map.insert(
            "neg-model".into(),
            ModelPriceOverride {
                input_per_million: -1.0,
                output_per_million: 10.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
            },
        );
        let overrides = RateTable::from_overrides(&overrides_map);
        assert!(overrides.get_exact("neg-model").is_none());

        let rec = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: 1_700_000_000_000,
            model: "my-model[1m]".into(),
            rate_model: None,
            session_id: "s1".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_000_000,
                cached_input_tokens: 1_000_000,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(-5.0),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };
        let priced = price_usage(&table, &rec, Some(&overrides));
        assert_eq!(priced.cost_source, CostSource::ModelPriced);
        assert!((priced.cost_usd - 7.0).abs() < 1e-9);
        assert_eq!(cache_savings_usd(&table, &rec, Some(&overrides)), 0.0);

        let mut ratio_map = BTreeMap::new();
        ratio_map.insert(
            "claude-opus-4-6".into(),
            ModelPriceOverride {
                input_per_million: 10.0,
                output_per_million: 50.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
            },
        );
        let base_table = RateTable::built_in_fallback();
        let ratio_overrides = RateTable::from_overrides_with_base(&ratio_map, &base_table);
        let ratio_rec = UsageRecord {
            model: "claude-opus-4-6".into(),
            totals: UsageTokenTotals {
                uncached_input_tokens: 0,
                cached_input_tokens: 100_000,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            reported_cost_usd: None,
            ..rec.clone()
        };
        let ratio_priced = price_usage(&base_table, &ratio_rec, Some(&ratio_overrides));
        assert!((ratio_priced.cost_usd - 0.1).abs() < 1e-6);

        let extreme_rep = UsageRecord {
            model: "claude-opus-4-6".into(),
            totals: UsageTokenTotals {
                uncached_input_tokens: 1,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            reported_cost_usd: Some(f64::MAX),
            ..rec.clone()
        };
        let extreme_priced = price_usage(&base_table, &extreme_rep, None);
        assert_eq!(extreme_priced.cost_source, CostSource::ModelPriced);
        assert!(extreme_priced.cost_usd.is_finite());

        let tiny_rate_doc = json!({
            "custom/tiny-scale": {
                "input_cost_per_token": 1e-305,
                "output_cost_per_token": 1e-305
            }
        });
        let tiny_table = RateTable::parse_litellm_json(&tiny_rate_doc);
        let overflow_scale_rep = UsageRecord {
            model: "tiny-scale".into(),
            reported_cost_usd: Some(MAX_REPORTED_COST_USD),
            ..extreme_rep
        };
        let overflow_scale_priced = price_usage(&tiny_table, &overflow_scale_rep, None);
        assert_eq!(
            overflow_scale_priced.cost_source,
            CostSource::ProviderReported
        );
        assert!(overflow_scale_priced.category_cost_usd.is_none());
        assert_eq!(overflow_scale_priced.speed_premium_usd, 0.0);

        let neg_reported = UsageRecord {
            model: "unknown-model".into(),
            reported_cost_usd: Some(-3.0),
            ..rec
        };
        let unpriced = price_usage(&table, &neg_reported, None);
        assert_eq!(unpriced.cost_source, CostSource::Unpriced);
        assert_eq!(unpriced.cost_usd, 0.0);
    }

    #[test]
    fn load_cached_rates_rejects_empty_json_as_stale_and_returns_mtime_when_valid() {
        let dir =
            std::env::temp_dir().join(format!("ai_usage_rates_empty_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let empty_path = dir.join("empty-rates.json");
        fs::write(&empty_path, "{}").unwrap();
        let (_, fresh_empty, stamp_empty) = load_cached_rates_from(&empty_path);
        assert!(fresh_empty.is_none());
        assert!(stamp_empty.is_none());

        let valid_path = dir.join("valid-rates.json");
        fs::write(
            &valid_path,
            r#"{"custom/unit-test-only-model-999":{"input_cost_per_token":0.000003,"output_cost_per_token":0.000015}}"#,
        )
        .unwrap();
        let (table, fresh_valid, stamp_valid) = load_cached_rates_from(&valid_path);
        assert!(fresh_valid.is_some());
        assert!(stamp_valid.is_some());
        assert!(table.lookup("unit-test-only-model-999").is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn overrides_preserve_speeds_context_tiers_cw1h_and_ag_base_ratios() {
        let doc = json!({
            "anthropic/claude-opus-4-6": {
                "input_cost_per_token": 0.000005,
                "output_cost_per_token": 0.000025,
                "cache_read_input_token_cost": 0.0000005,
                "cache_creation_input_token_cost": 0.00000625,
                "cache_creation_input_token_cost_above_1hr": 0.00001,
                "input_cost_per_token_above_200k_tokens": 0.00001,
                "output_cost_per_token_above_200k_tokens": 0.0000375,
                "provider_specific_entry": { "fast": 6.0 }
            }
        });
        let base =
            RateTable::parse_litellm_json(&doc).merge_fallback(RateTable::built_in_fallback());
        let mut overrides_map = BTreeMap::new();
        overrides_map.insert(
            "claude-opus-4-6".into(),
            ModelPriceOverride {
                input_per_million: 10.0,
                output_per_million: 50.0,
                cache_read_per_million: None,
                cache_write_per_million: Some(12.5),
            },
        );
        overrides_map.insert(
            "gemini-3.5-flash-high".into(),
            ModelPriceOverride {
                input_per_million: 0.6,
                output_per_million: 5.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
            },
        );
        let overrides = RateTable::from_overrides_with_base(&overrides_map, &base);

        let fast_rec = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: 1_700_000_000_000,
            model: "claude-opus-4-6".into(),
            rate_model: None,
            session_id: "s1".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 100_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 100_000,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 100_000,
            reported_cost_usd: None,
            speed: UsageSpeed::Fast,
            dedupe_key: None,
        };
        let fast_priced = price_usage(&base, &fast_rec, Some(&overrides));
        assert!((fast_priced.cost_usd - 18.0).abs() < 1e-6);
        assert!((fast_priced.speed_premium_usd - 15.0).abs() < 1e-6);

        let long_ctx_rec = UsageRecord {
            totals: UsageTokenTotals {
                uncached_input_tokens: 300_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100_000,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            speed: UsageSpeed::Standard,
            ..fast_rec.clone()
        };
        let long_ctx_priced = price_usage(&base, &long_ctx_rec, Some(&overrides));
        assert!((long_ctx_priced.cost_usd - 13.5).abs() < 1e-6);

        let fallback_long_ctx = price_usage(&RateTable::built_in_fallback(), &long_ctx_rec, None);
        assert!((fallback_long_ctx.cost_usd - 6.75).abs() < 1e-6);

        let ag_rec = UsageRecord {
            model: "gemini-3.5-flash-high".into(),
            totals: UsageTokenTotals {
                uncached_input_tokens: 0,
                cached_input_tokens: 1_000_000,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            speed: UsageSpeed::Standard,
            ..fast_rec
        };
        let ag_priced = price_usage(&base, &ag_rec, Some(&overrides));
        assert!((ag_priced.cost_usd - 0.06).abs() < 1e-6);

        let multi_tier_doc = json!({
            "custom/multi-tier-model": {
                "input_cost_per_token": 0.000001,
                "output_cost_per_token": 0.000004,
                "input_cost_per_token_priority": 0.000002,
                "output_cost_per_token_priority": 0.000008,
                "input_cost_per_token_above_100k_tokens": 0.000003,
                "output_cost_per_token_above_100k_tokens": 0.000009,
                "input_cost_per_token_above_200k_tokens_priority": 0.000010
            }
        });
        let multi = RateTable::parse_litellm_json(&multi_tier_doc);
        let std_above_200k = UsageRecord {
            model: "multi-tier-model".into(),
            totals: UsageTokenTotals {
                uncached_input_tokens: 250_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100_000,
                reasoning_tokens: 0,
            },
            speed: UsageSpeed::Standard,
            ..ag_rec.clone()
        };
        let p_std_200k = price_usage(&multi, &std_above_200k, None);
        assert!((p_std_200k.cost_usd - 1.65).abs() < 1e-6);

        let fast_above_100k = UsageRecord {
            model: "multi-tier-model".into(),
            totals: UsageTokenTotals {
                uncached_input_tokens: 150_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100_000,
                reasoning_tokens: 0,
            },
            speed: UsageSpeed::Fast,
            ..ag_rec.clone()
        };
        let p_fast_100k = price_usage(&multi, &fast_above_100k, None);
        assert!((p_fast_100k.cost_usd - 2.70).abs() < 1e-6);
        assert!(p_fast_100k.speed_premium_usd > 0.0);

        let fast_above_200k = UsageRecord {
            speed: UsageSpeed::Fast,
            ..std_above_200k
        };
        let p_fast_200k = price_usage(&multi, &fast_above_200k, None);
        assert!((p_fast_200k.cost_usd - 4.30).abs() < 1e-6);

        let output_only_doc = json!({
            "custom/out-only-tier": {
                "input_cost_per_token": 0.000001,
                "output_cost_per_token": 0.000004,
                "output_cost_per_token_above_100k_tokens": 0.000009
            }
        });
        let out_only = RateTable::parse_litellm_json(&output_only_doc);
        let below_100k = UsageRecord {
            model: "out-only-tier".into(),
            totals: UsageTokenTotals {
                uncached_input_tokens: 50_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100_000,
                reasoning_tokens: 0,
            },
            speed: UsageSpeed::Standard,
            ..fast_above_200k.clone()
        };
        assert!((price_usage(&out_only, &below_100k, None).cost_usd - 0.45).abs() < 1e-6);
        let above_100k = UsageRecord {
            totals: UsageTokenTotals {
                uncached_input_tokens: 150_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100_000,
                reasoning_tokens: 0,
            },
            ..below_100k
        };
        assert!((price_usage(&out_only, &above_100k, None).cost_usd - 1.05).abs() < 1e-6);
    }

    #[test]
    fn reported_cost_scales_cache_savings_proportionally_and_zero_for_free() {
        let doc = json!({
            "custom/savings-model": {
                "input_cost_per_token": 0.000010,
                "output_cost_per_token": 0.000030,
                "cache_read_input_token_cost": 0.000001
            }
        });
        let table = RateTable::parse_litellm_json(&doc);
        let base_rec = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: 1_795_000_000_000,
            model: "savings-model".into(),
            rate_model: None,
            session_id: "s-save".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 0,
                cached_input_tokens: 1_000_000,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(0.0),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };
        let rate = table.lookup("savings-model");
        let (free, free_savings) = price_and_savings_with_rate(
            rate,
            false,
            base_rec.totals,
            0,
            base_rec.reported_cost_usd,
            base_rec.speed,
        );
        assert_eq!(free.cost_usd, 0.0);
        assert_eq!(free_savings, 0.0);
        assert_eq!(cache_savings_usd(&table, &base_rec, None), 0.0);

        let disc_rec = UsageRecord {
            reported_cost_usd: Some(0.5),
            ..base_rec.clone()
        };
        let (disc, disc_savings) = price_and_savings_with_rate(
            rate,
            false,
            disc_rec.totals,
            0,
            disc_rec.reported_cost_usd,
            disc_rec.speed,
        );
        assert!((disc.cost_usd - 0.5).abs() < 1e-6);
        assert!((disc_savings - 4.5).abs() < 1e-6);
        assert!((cache_savings_usd(&table, &disc_rec, None) - 4.5).abs() < 1e-6);

        let huge_rec = UsageRecord {
            reported_cost_usd: Some(1e308),
            ..base_rec
        };
        let huge_priced = price_usage(&table, &huge_rec, None);
        assert!((huge_priced.cost_usd - 1.0).abs() < 1e-6);
        assert_eq!(huge_priced.cost_source, CostSource::ModelPriced);
    }

    #[test]
    fn context_tier_priority_carried_and_nonfinite_scale_rejected() {
        let doc = json!({
            "custom/tier-prio-model": {
                "input_cost_per_token": 0.000001,
                "output_cost_per_token": 0.000004,
                "input_cost_per_token_above_100k_tokens_priority": 0.000003,
                "output_cost_per_token_above_100k_tokens_priority": 0.000012,
                "output_cost_per_token_above_200k_tokens": 0.000008
            }
        });
        let table = RateTable::parse_litellm_json(&doc);
        let rate = table.lookup("tier-prio-model").unwrap();
        assert_eq!(rate.context_tiers.len(), 2);
        assert_eq!(rate.context_tiers[0].threshold_tokens, 200_000);
        let tier200 = &rate.context_tiers[0].rate;
        let fast200 = tier200.fast.expect("tier >200k preserves priority rates");
        assert!((fast200.input_cost_per_token - 0.000003).abs() < 1e-12);
        assert!((fast200.output_cost_per_token - 0.000024).abs() < 1e-12);

        let rec = UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: 1_700_000_000_000,
            model: "tier-prio-model".into(),
            rate_model: None,
            session_id: "s-prio".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 250_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100_000,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Fast,
            dedupe_key: None,
        };
        let priced = price_usage(&table, &rec, None);
        assert!((priced.cost_usd - 3.15).abs() < 1e-6);
        assert!(priced.speed_premium_usd > 2.0);

        let overflow_rates = TokenRates {
            input_cost_per_token: 1e10,
            output_cost_per_token: 1.0,
            cache_read_cost_per_token: 0.0,
            cache_creation_cost_per_token: 0.0,
            cache_creation_1h_cost_per_token: 0.0,
        };
        assert!(scale_token_rates(overflow_rates, 1e308).is_none());
    }

    #[test]
    fn zero_base_rates_and_null_or_zero_context_tiers_are_handled_safely() {
        let doc = json!({
            "provider_a/zero-out-model": {
                "input_cost_per_token": 0.000001,
                "output_cost_per_token": 0.0,
                "output_cost_per_token_priority": 0.000012,
                "input_cost_per_token_priority": 0.000002,
                "input_cost_per_token_above_200k_tokens": 0.000003
            },
            "provider_a/zero-in-model": {
                "input_cost_per_token": 0.0,
                "output_cost_per_token": 0.000005,
                "cache_read_input_token_cost": 0.0,
                "input_cost_per_token_above_100k_tokens": 0.000002
            },
            "provider_a/null-tier-model": {
                "input_cost_per_token": 0.000001,
                "output_cost_per_token": 0.000004,
                "input_cost_per_token_above_200k_tokens": null,
                "input_cost_per_token_above_0k_tokens": 0.000009,
                "input_cost_per_token_above_128k_tokens": 0.000002
            },
            "provider_b/null-tier-model": {
                "input_cost_per_token": 0.000001,
                "output_cost_per_token": 0.000004,
                "input_cost_per_token_above_128k_tokens": 0.000002
            }
        });
        let table = RateTable::parse_litellm_json(&doc);

        let zero_out = table.lookup("zero-out-model").unwrap();
        let fast200 = zero_out.context_tiers[0].rate.fast.unwrap();
        assert!((fast200.input_cost_per_token - 0.000006).abs() < 1e-12);
        assert!((fast200.output_cost_per_token - 0.000012).abs() < 1e-12);

        let zero_in = table.lookup("zero-in-model").unwrap();
        let tier100 = zero_in.context_tiers[0].rate.standard;
        assert_eq!(tier100.cache_read_cost_per_token, 0.0);

        let alias_rate = table
            .lookup("null-tier-model")
            .expect("null and 0k tiers should not drop bare alias");
        assert_eq!(alias_rate.context_tiers.len(), 1);
        assert_eq!(alias_rate.context_tiers[0].threshold_tokens, 128_000);
    }

    #[test]
    fn built_in_fallback_prices_fast_opus_and_200k_tier_boundary() {
        let table = RateTable::built_in_fallback();
        let mk = |prompt_tokens: u64, speed: UsageSpeed| UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: 1_795_000_000_000,
            model: "claude-opus-4-6".into(),
            rate_model: None,
            session_id: "s-opus".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: prompt_tokens,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100_000,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed,
            dedupe_key: None,
        };

        let std_at_200k = price_usage(&table, &mk(200_000, UsageSpeed::Standard), None);
        let fast_at_200k = price_usage(&table, &mk(200_000, UsageSpeed::Fast), None);
        assert!((std_at_200k.cost_usd - 3.5).abs() < 1e-6);
        assert!((fast_at_200k.cost_usd - 21.0).abs() < 1e-6);
        assert!((fast_at_200k.speed_premium_usd - 17.5).abs() < 1e-6);

        let std_above_200k = price_usage(&table, &mk(200_001, UsageSpeed::Standard), None);
        let fast_above_200k = price_usage(&table, &mk(200_001, UsageSpeed::Fast), None);
        assert!(std_above_200k.cost_usd > std_at_200k.cost_usd + 2.0);
        assert!((fast_above_200k.cost_usd - std_above_200k.cost_usd * 6.0).abs() < 1e-6);
        assert!(
            (fast_above_200k.speed_premium_usd
                - (fast_above_200k.cost_usd - std_above_200k.cost_usd))
                .abs()
                < 1e-6
        );

        let catalog_std_only = json!({
            "claude-opus-4-6": {
                "input_cost_per_token": 0.000005,
                "output_cost_per_token": 0.000025,
                "cache_read_input_token_cost": 0.0000005,
                "cache_creation_input_token_cost": 0.00000625,
                "input_cost_per_token_above_200k_tokens": 0.00001,
                "output_cost_per_token_above_200k_tokens": 0.0000375
            }
        });
        let merged = RateTable::parse_litellm_json(&catalog_std_only)
            .merge_fallback(RateTable::built_in_fallback());
        let merged_fast_base = price_usage(&merged, &mk(200_000, UsageSpeed::Fast), None);
        assert!((merged_fast_base.cost_usd - 21.0).abs() < 1e-6);
        assert!((merged_fast_base.speed_premium_usd - 17.5).abs() < 1e-6);
        let merged_std_tier = price_usage(&merged, &mk(200_001, UsageSpeed::Standard), None);
        let merged_fast_tier = price_usage(&merged, &mk(200_001, UsageSpeed::Fast), None);
        assert!((merged_fast_tier.cost_usd - merged_std_tier.cost_usd * 6.0).abs() < 1e-6);
        assert!(merged_fast_tier.speed_premium_usd > 20.0);

        let catalog_no_tiers = json!({
            "claude-opus-4-6": {
                "input_cost_per_token": 0.000006,
                "output_cost_per_token": 0.000030,
                "cache_read_input_token_cost": 0.0000006,
                "cache_creation_input_token_cost": 0.0000075
            }
        });
        let merged_no_tiers = RateTable::parse_litellm_json(&catalog_no_tiers)
            .merge_fallback(RateTable::built_in_fallback());
        let nt_std_200 = price_usage(&merged_no_tiers, &mk(200_000, UsageSpeed::Standard), None);
        let nt_std_201 = price_usage(&merged_no_tiers, &mk(200_001, UsageSpeed::Standard), None);
        let nt_fast_201 = price_usage(&merged_no_tiers, &mk(200_001, UsageSpeed::Fast), None);
        assert!(nt_std_201.cost_usd > nt_std_200.cost_usd + 2.0);
        assert!((nt_fast_201.cost_usd - nt_std_201.cost_usd * 6.0).abs() < 1e-6);

        let catalog_2x_fast = json!({
            "claude-opus-4-6": {
                "input_cost_per_token": 0.000005,
                "output_cost_per_token": 0.000025,
                "cache_read_input_token_cost": 0.0000005,
                "cache_creation_input_token_cost": 0.00000625,
                "provider_specific_entry": {
                    "fast": 2.0
                }
            }
        });
        let merged_2x = RateTable::parse_litellm_json(&catalog_2x_fast)
            .merge_fallback(RateTable::built_in_fallback());
        let two_std_201 = price_usage(&merged_2x, &mk(200_001, UsageSpeed::Standard), None);
        let two_fast_201 = price_usage(&merged_2x, &mk(200_001, UsageSpeed::Fast), None);
        assert!((two_fast_201.cost_usd - two_std_201.cost_usd * 2.0).abs() < 1e-6);
    }
}
