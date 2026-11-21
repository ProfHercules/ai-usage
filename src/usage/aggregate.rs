use chrono::{Duration, TimeZone, Utc};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::path::Path;

use super::format::{HOUR_MS, LocalDayCache, month_key, parse_ymd, shorten_home_path};
use super::pricing::{
    CostSource, ModelRate, RateTable, price_and_savings_with_rate, resolve_effective_rate,
};
use super::project::ProjectRootResolver;
use super::providers::antigravity::antigravity_rate_model;
use super::types::{
    CategoryCost, ChartResolution, CostQuality, DailyTotals, HourlyTotals, MergedUsage,
    ModelTotals, PeriodProviderValue, ProjectTotals, ProviderTotals, SpeedCost,
    UNASSIGNED_PROJECT_KEY, UsageBucket, UsageProviderKind, UsageRecord, UsageSpeed,
    UsageTokenTotals, UsageWindow,
};

#[derive(Default)]
struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for c in chunks {
            let word = u64::from_ne_bytes(*c);
            h = (h.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        if !rem.is_empty() {
            let mut tail = 0u64;
            for (i, &b) in rem.iter().enumerate() {
                tail |= u64::from(b) << (i * 8);
            }
            h = (h.rotate_left(5) ^ tail).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;
type FxHashSet<T> = HashSet<T, BuildHasherDefault<FxHasher>>;

pub fn resolve_model_aliases(aliases: &BTreeMap<String, String>) -> HashMap<String, String> {
    let trimmed: HashMap<&str, &str> = aliases
        .iter()
        .filter_map(|(k, v)| {
            let k = k.trim();
            let v = v.trim();
            (!k.is_empty() && !v.is_empty()).then_some((k, v))
        })
        .collect();

    let mut memo: HashMap<&str, Option<String>> = HashMap::new();
    for &model in trimmed.keys() {
        if memo.contains_key(model) {
            continue;
        }
        let mut path: Vec<&str> = Vec::new();
        let mut target = model;
        while let Some(&next) = trimmed.get(target)
            && !memo.contains_key(target)
        {
            path.push(target);
            memo.insert(target, None);
            target = next;
        }
        let terminal = if trimmed.contains_key(target) {
            memo.get(target).cloned().flatten()
        } else {
            Some(target.to_string())
        };
        for alias in path {
            memo.insert(alias, terminal.clone());
        }
    }
    let mut resolved = HashMap::new();
    for (k, v) in memo {
        if let Some(target) = v {
            resolved.insert(k.to_string(), target);
        }
    }
    resolved
}

fn valid_reported_cost(cost: Option<f64>) -> Option<f64> {
    cost.filter(|v| v.is_finite() && *v >= 0.0)
}

pub fn merge_usage_copies(held: &UsageRecord, copy: &UsageRecord) -> UsageRecord {
    let a = held.totals;
    let b = copy.totals;
    let reported_cost_usd = match (
        valid_reported_cost(held.reported_cost_usd),
        valid_reported_cost(copy.reported_cost_usd),
    ) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (a, b) => a.or(b),
    };
    let mut merged = held.clone();
    if merged.session_id.is_empty() && !copy.session_id.is_empty() {
        merged.session_id = copy.session_id.clone();
    }
    if merged.project.is_none() && copy.project.is_some() {
        merged.project = copy.project.clone();
    }
    merged.cache_creation_1h_tokens = held
        .cache_creation_1h_tokens
        .max(copy.cache_creation_1h_tokens);
    merged.totals = UsageTokenTotals {
        uncached_input_tokens: a.uncached_input_tokens.max(b.uncached_input_tokens),
        cached_input_tokens: a.cached_input_tokens.max(b.cached_input_tokens),
        cache_creation_tokens: a.cache_creation_tokens.max(b.cache_creation_tokens),
        output_tokens: a.output_tokens.max(b.output_tokens),
        reasoning_tokens: a.reasoning_tokens.max(b.reasoning_tokens),
    };
    merged.reported_cost_usd = reported_cost_usd;
    merged
}

const NONE_IDX: u32 = u32::MAX;

#[derive(Default)]
struct StringPool {
    values: Vec<String>,
    index: FxHashMap<String, u32>,
}

impl StringPool {
    #[inline]
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.index.get(s) {
            return id;
        }
        let id = self.values.len() as u32;
        self.values.push(s.to_string());
        self.index.insert(s.to_string(), id);
        id
    }

    #[inline]
    fn get(&self, id: u32) -> &str {
        &self.values[id as usize]
    }
}

#[derive(Clone, Copy)]
struct CompactRecord {
    model_idx: u32,
    rate_model_idx: u32,
    raw_model_idx: u32,
    session_idx: u32,
    totals: UsageTokenTotals,
    cache_creation_1h_tokens: u64,
    reported_cost_usd: Option<f64>,
    speed: UsageSpeed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BucketKey {
    day_idx: u32,
    hour_start_ms: Option<i64>,
    provider: UsageProviderKind,
    model_idx: u32,
    project_idx: u32,
}

struct MutableBucket {
    totals: UsageTokenTotals,
    cost_usd: f64,
    cache_savings_usd: f64,
    category_cost: CategoryCost,
    speed_cost: SpeedCost,
    records: u64,
    unpriced_records: u64,
    unpriced_tokens: u64,
    provider_reported_records: u64,
    sessions: FxHashSet<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RateCacheKey {
    model_idx: u32,
    rate_model_idx: u32,
    raw_model_idx: u32,
}

pub fn aggregate_records(
    records: &[UsageRecord],
    window: &UsageWindow,
    rates: &RateTable,
    overrides: Option<&RateTable>,
    aliases: &HashMap<String, String>,
    project_resolver: &mut ProjectRootResolver,
) -> Vec<UsageBucket> {
    let mut buckets: FxHashMap<BucketKey, MutableBucket> = FxHashMap::default();
    let mut seen: FxHashMap<(UsageProviderKind, &str), (BucketKey, CompactRecord)> =
        FxHashMap::default();
    let mut day_cache = LocalDayCache::default();

    let mut day_pool = StringPool::default();
    let mut model_pool = StringPool::default();
    let mut proj_pool = StringPool::default();
    let mut sess_pool = StringPool::default();
    let mut raw_proj_map: FxHashMap<&str, u32> = FxHashMap::default();
    let mut rate_memo: FxHashMap<RateCacheKey, (Option<&ModelRate>, bool)> = FxHashMap::default();

    // Pre-compute alias targets once per distinct alias (tiny map) so inner loop avoids String allocs.
    let mut alias_targets: FxHashMap<&str, (u32, u32, u32)> = FxHashMap::default();
    let has_aliases = !aliases.is_empty();
    if has_aliases {
        for (src, dst) in aliases {
            let dst_idx = model_pool.intern(dst);
            let ag_rm = {
                let rm = antigravity_rate_model(dst);
                if rm != *dst {
                    model_pool.intern(&rm)
                } else {
                    NONE_IDX
                }
            };
            let pi_rm = dst
                .find('/')
                .map(|idx| model_pool.intern(&dst[idx + 1..]))
                .unwrap_or(NONE_IDX);
            alias_targets.insert(src.as_str(), (dst_idx, ag_rm, pi_rm));
        }
    }

    let hourly_bounds = match (window.since_time_ms, window.until_time_ms) {
        (Some(s), Some(u)) if window.resolution == ChartResolution::Hour => Some((s, u)),
        _ => None,
    };

    let (coarse_min_ms, coarse_max_ms) = if let Some((s, u)) = hourly_bounds {
        (s, u)
    } else {
        let cmin = parse_ymd(&window.since_day)
            .and_then(|d| (d - Duration::days(1)).and_hms_opt(0, 0, 0))
            .map(|dt| Utc.from_utc_datetime(&dt).timestamp_millis())
            .unwrap_or(i64::MIN);
        let cmax = parse_ymd(&window.until_day)
            .and_then(|d| (d + Duration::days(2)).and_hms_opt(0, 0, 0))
            .map(|dt| Utc.from_utc_datetime(&dt).timestamp_millis())
            .unwrap_or(i64::MAX);
        (cmin, cmax)
    };

    for raw in records {
        if raw.timestamp_ms < coarse_min_ms || raw.timestamp_ms >= coarse_max_ms {
            continue;
        }

        let (day_idx, hour_start_ms) = if let Some((since_ms, until_ms)) = hourly_bounds {
            if raw.timestamp_ms < since_ms || raw.timestamp_ms >= until_ms {
                continue;
            }
            let hour_idx = (raw.timestamp_ms - since_ms).div_euclid(HOUR_MS);
            let h_start = since_ms + hour_idx * HOUR_MS;
            let day_str = day_cache.day_for_ms(h_start);
            (day_pool.intern(day_str), Some(h_start))
        } else {
            let actual_day = day_cache.day_for_ms(raw.timestamp_ms);
            if actual_day < window.since_day.as_str() || actual_day > window.until_day.as_str() {
                continue;
            }
            let d_idx = match window.resolution {
                ChartResolution::Hour | ChartResolution::Day => day_pool.intern(actual_day),
                ChartResolution::Week => {
                    let w = day_cache.week_for_ms(raw.timestamp_ms);
                    day_pool.intern(&w)
                }
                ChartResolution::Month => {
                    let m = month_key(actual_day);
                    day_pool.intern(&m)
                }
            };
            (d_idx, None)
        };

        let project_idx = match raw.project.as_deref() {
            Some(raw_p) => {
                let trimmed = raw_p.trim();
                if trimmed.is_empty() {
                    NONE_IDX
                } else if let Some(&id) = raw_proj_map.get(trimmed) {
                    id
                } else {
                    let resolved = project_resolver.resolve(trimmed);
                    let id = proj_pool.intern(&resolved);
                    raw_proj_map.insert(trimmed, id);
                    id
                }
            }
            None => NONE_IDX,
        };

        let (model_idx, rate_model_idx, raw_model_idx) = if has_aliases
            && let Some(&(dst_idx, ag_rm, pi_rm)) = alias_targets.get(raw.model.trim())
        {
            let rm_idx = match raw.provider {
                UsageProviderKind::Antigravity => ag_rm,
                UsageProviderKind::Pi => pi_rm,
                _ => NONE_IDX,
            };
            (dst_idx, rm_idx, model_pool.intern(&raw.model))
        } else {
            let m_idx = model_pool.intern(&raw.model);
            let rm_idx = raw
                .rate_model
                .as_deref()
                .map(|rm| model_pool.intern(rm))
                .unwrap_or(NONE_IDX);
            (m_idx, rm_idx, NONE_IDX)
        };

        let session_idx = if raw.session_id.is_empty() {
            NONE_IDX
        } else {
            sess_pool.intern(&raw.session_id)
        };

        let compact = CompactRecord {
            model_idx,
            rate_model_idx,
            raw_model_idx,
            session_idx,
            totals: raw.totals,
            cache_creation_1h_tokens: raw.cache_creation_1h_tokens,
            reported_cost_usd: raw.reported_cost_usd,
            speed: raw.speed,
        };

        let bkey = BucketKey {
            day_idx,
            hour_start_ms,
            provider: raw.provider,
            model_idx,
            project_idx,
        };

        if let Some(ref key) = raw.dedupe_key {
            if let Some((held_bkey, held)) = seen.get_mut(&(raw.provider, key.as_str())) {
                if held_bkey.project_idx == NONE_IDX && bkey.project_idx != NONE_IDX {
                    held_bkey.project_idx = bkey.project_idx;
                }
                if held.raw_model_idx == NONE_IDX && compact.raw_model_idx != NONE_IDX {
                    held.raw_model_idx = compact.raw_model_idx;
                }
                if held.session_idx == NONE_IDX && compact.session_idx != NONE_IDX {
                    held.session_idx = compact.session_idx;
                }
                let a = held.totals;
                let b = compact.totals;
                if raw.provider == UsageProviderKind::Grok {
                    held.reported_cost_usd = match (
                        valid_reported_cost(held.reported_cost_usd),
                        valid_reported_cost(compact.reported_cost_usd),
                    ) {
                        (Some(x), Some(y)) => Some(x.min(y)),
                        (x, y) => x.or(y),
                    };
                    held.totals = UsageTokenTotals {
                        uncached_input_tokens: a.uncached_input_tokens.min(b.uncached_input_tokens),
                        cached_input_tokens: a.cached_input_tokens.min(b.cached_input_tokens),
                        cache_creation_tokens: a.cache_creation_tokens.min(b.cache_creation_tokens),
                        output_tokens: a.output_tokens.min(b.output_tokens),
                        reasoning_tokens: a.reasoning_tokens.min(b.reasoning_tokens),
                    };
                } else {
                    held.reported_cost_usd = match (
                        valid_reported_cost(held.reported_cost_usd),
                        valid_reported_cost(compact.reported_cost_usd),
                    ) {
                        (Some(x), Some(y)) => Some(x.max(y)),
                        (x, y) => x.or(y),
                    };
                    held.cache_creation_1h_tokens = held
                        .cache_creation_1h_tokens
                        .max(compact.cache_creation_1h_tokens);
                    held.totals = UsageTokenTotals {
                        uncached_input_tokens: a.uncached_input_tokens.max(b.uncached_input_tokens),
                        cached_input_tokens: a.cached_input_tokens.max(b.cached_input_tokens),
                        cache_creation_tokens: a.cache_creation_tokens.max(b.cache_creation_tokens),
                        output_tokens: a.output_tokens.max(b.output_tokens),
                        reasoning_tokens: a.reasoning_tokens.max(b.reasoning_tokens),
                    };
                }
            } else {
                seen.insert((raw.provider, key.as_str()), (bkey, compact));
            }
        } else {
            accumulate_into_buckets(
                &mut buckets,
                bkey,
                compact,
                &model_pool,
                rates,
                overrides,
                &mut rate_memo,
            );
        }
    }

    for (bkey, rec) in seen.into_values() {
        accumulate_into_buckets(
            &mut buckets,
            bkey,
            rec,
            &model_pool,
            rates,
            overrides,
            &mut rate_memo,
        );
    }

    buckets
        .into_iter()
        .map(|(k, b)| UsageBucket {
            day: day_pool.get(k.day_idx).to_string(),
            hour_start_ms: k.hour_start_ms,
            provider: k.provider,
            model: model_pool.get(k.model_idx).to_string(),
            project: (k.project_idx != NONE_IDX).then(|| proj_pool.get(k.project_idx).to_string()),
            totals: b.totals,
            cost_usd: b.cost_usd,
            cache_savings_usd: b.cache_savings_usd,
            category_cost: b.category_cost,
            speed_cost: b.speed_cost,
            records: b.records,
            unpriced_records: b.unpriced_records,
            unpriced_tokens: b.unpriced_tokens,
            provider_reported_records: b.provider_reported_records,
            sessions: b
                .sessions
                .into_iter()
                .map(|id| sess_pool.get(id).to_string())
                .collect(),
        })
        .collect()
}

fn accumulate_into_buckets<'a>(
    buckets: &mut FxHashMap<BucketKey, MutableBucket>,
    bkey: BucketKey,
    rec: CompactRecord,
    model_pool: &StringPool,
    rates: &'a RateTable,
    overrides: Option<&'a RateTable>,
    rate_memo: &mut FxHashMap<RateCacheKey, (Option<&'a ModelRate>, bool)>,
) {
    let rkey = RateCacheKey {
        model_idx: rec.model_idx,
        rate_model_idx: rec.rate_model_idx,
        raw_model_idx: rec.raw_model_idx,
    };
    let (rate, is_override) = *rate_memo.entry(rkey).or_insert_with(|| {
        let model = model_pool.get(rec.model_idx);
        let rate_model =
            (rec.rate_model_idx != NONE_IDX).then(|| model_pool.get(rec.rate_model_idx));
        let raw_model = (rec.raw_model_idx != NONE_IDX).then(|| model_pool.get(rec.raw_model_idx));
        resolve_effective_rate(rates, model, rate_model, raw_model, overrides)
    });

    let (priced, savings) = price_and_savings_with_rate(
        rate,
        is_override,
        rec.totals,
        rec.cache_creation_1h_tokens,
        rec.reported_cost_usd,
        rec.speed,
    );

    let bucket = buckets.entry(bkey).or_insert_with(|| MutableBucket {
        totals: UsageTokenTotals::default(),
        cost_usd: 0.0,
        cache_savings_usd: 0.0,
        category_cost: CategoryCost::default(),
        speed_cost: SpeedCost::default(),
        records: 0,
        unpriced_records: 0,
        unpriced_tokens: 0,
        provider_reported_records: 0,
        sessions: FxHashSet::default(),
    });

    bucket.totals.add_assign(rec.totals);
    bucket.cost_usd += priced.cost_usd;
    bucket.cache_savings_usd += savings;
    match priced.category_cost_usd {
        Some(cat) => bucket.category_cost.add_assign(cat),
        None => bucket.category_cost.unsplit += priced.cost_usd,
    }
    match rec.speed {
        UsageSpeed::Standard => bucket.speed_cost.standard += priced.cost_usd,
        UsageSpeed::Fast => bucket.speed_cost.fast += priced.cost_usd,
        UsageSpeed::Ultrafast => bucket.speed_cost.ultrafast += priced.cost_usd,
    }
    bucket.speed_cost.premium += priced.speed_premium_usd;

    bucket.records += 1;
    match priced.cost_source {
        CostSource::Unpriced => {
            bucket.unpriced_records += 1;
            bucket.unpriced_tokens = bucket
                .unpriced_tokens
                .saturating_add(rec.totals.total_tokens());
        }
        CostSource::ProviderReported => {
            bucket.provider_reported_records += 1;
        }
        CostSource::ModelPriced => {}
    }
    if rec.session_idx != NONE_IDX {
        bucket.sessions.insert(rec.session_idx);
    }
}

pub fn merge_buckets<F>(
    buckets: &[UsageBucket],
    hidden_providers: &BTreeSet<UsageProviderKind>,
    mut predicate: F,
) -> MergedUsage
where
    F: FnMut(&UsageBucket) -> bool,
{
    let mut totals = UsageTokenTotals::default();
    let mut cost_usd = 0.0;
    let mut records = 0u64;
    let mut category_cost = CategoryCost::default();
    let mut speed_cost = SpeedCost::default();
    let mut cost_quality = CostQuality::default();

    struct ProvAcc<'a> {
        cost_usd: f64,
        total_tokens: u64,
        records: u64,
        sessions: FxHashSet<&'a str>,
    }
    let mut by_provider: BTreeMap<UsageProviderKind, ProvAcc<'_>> = BTreeMap::new();

    struct ModelAcc<'a> {
        provider: UsageProviderKind,
        model: &'a str,
        cost_usd: f64,
        tokens: UsageTokenTotals,
        records: u64,
        unpriced_records: u64,
        unpriced_tokens: u64,
    }
    let mut by_model: FxHashMap<(UsageProviderKind, &str), ModelAcc<'_>> = FxHashMap::default();

    struct ProjAcc<'a> {
        project_key: &'a str,
        cost_usd: f64,
        tokens: UsageTokenTotals,
        records: u64,
        sessions: FxHashSet<(UsageProviderKind, &'a str)>,
        provider_tokens: FxHashMap<UsageProviderKind, u64>,
    }
    let mut by_project: FxHashMap<&str, ProjAcc<'_>> = FxHashMap::default();

    let mut by_day: BTreeMap<&str, (f64, u64, BTreeMap<UsageProviderKind, PeriodProviderValue>)> =
        BTreeMap::new();
    let mut by_hour: BTreeMap<i64, (f64, u64, BTreeMap<UsageProviderKind, PeriodProviderValue>)> =
        BTreeMap::new();

    for bucket in buckets {
        if hidden_providers.contains(&bucket.provider) || !predicate(bucket) {
            continue;
        }
        let b_tokens = bucket.totals.total_tokens();
        totals.add_assign(bucket.totals);
        cost_usd += bucket.cost_usd;
        records += bucket.records;
        category_cost.add_assign(bucket.category_cost);
        speed_cost.add_assign(bucket.speed_cost);

        cost_quality.cache_savings_usd += bucket.cache_savings_usd;
        cost_quality.provider_reported_records += bucket.provider_reported_records;
        cost_quality.unpriced_records += bucket.unpriced_records;
        let priced_by_model = bucket
            .records
            .saturating_sub(bucket.provider_reported_records)
            .saturating_sub(bucket.unpriced_records);
        cost_quality.model_priced_records += priced_by_model;

        let prov = by_provider
            .entry(bucket.provider)
            .or_insert_with(|| ProvAcc {
                cost_usd: 0.0,
                total_tokens: 0,
                records: 0,
                sessions: FxHashSet::default(),
            });
        prov.cost_usd += bucket.cost_usd;
        prov.total_tokens = prov.total_tokens.saturating_add(b_tokens);
        prov.records += bucket.records;
        for s in &bucket.sessions {
            prov.sessions.insert(s.as_str());
        }

        let m_acc = by_model
            .entry((bucket.provider, bucket.model.as_str()))
            .or_insert_with(|| ModelAcc {
                provider: bucket.provider,
                model: bucket.model.as_str(),
                cost_usd: 0.0,
                tokens: UsageTokenTotals::default(),
                records: 0,
                unpriced_records: 0,
                unpriced_tokens: 0,
            });
        m_acc.cost_usd += bucket.cost_usd;
        m_acc.tokens.add_assign(bucket.totals);
        m_acc.records += bucket.records;
        m_acc.unpriced_records += bucket.unpriced_records;
        m_acc.unpriced_tokens = m_acc.unpriced_tokens.saturating_add(bucket.unpriced_tokens);

        let proj_key = bucket
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(UNASSIGNED_PROJECT_KEY);
        let p_acc = by_project.entry(proj_key).or_insert_with(|| ProjAcc {
            project_key: proj_key,
            cost_usd: 0.0,
            tokens: UsageTokenTotals::default(),
            records: 0,
            sessions: FxHashSet::default(),
            provider_tokens: FxHashMap::default(),
        });
        p_acc.cost_usd += bucket.cost_usd;
        p_acc.tokens.add_assign(bucket.totals);
        p_acc.records += bucket.records;
        for s in &bucket.sessions {
            p_acc.sessions.insert((bucket.provider, s.as_str()));
        }
        let prov_tok = p_acc.provider_tokens.entry(bucket.provider).or_insert(0);
        *prov_tok = prov_tok.saturating_add(b_tokens);

        let d_entry = by_day
            .entry(bucket.day.as_str())
            .or_insert_with(|| (0.0, 0, BTreeMap::new()));
        d_entry.0 += bucket.cost_usd;
        d_entry.1 = d_entry.1.saturating_add(b_tokens);
        let d_prov = d_entry.2.entry(bucket.provider).or_default();
        d_prov.cost_usd += bucket.cost_usd;
        d_prov.total_tokens = d_prov.total_tokens.saturating_add(b_tokens);

        if let Some(hour_ms) = bucket.hour_start_ms {
            let h_entry = by_hour
                .entry(hour_ms)
                .or_insert_with(|| (0.0, 0, BTreeMap::new()));
            h_entry.0 += bucket.cost_usd;
            h_entry.1 = h_entry.1.saturating_add(b_tokens);
            let h_prov = h_entry.2.entry(bucket.provider).or_default();
            h_prov.cost_usd += bucket.cost_usd;
            h_prov.total_tokens = h_prov.total_tokens.saturating_add(b_tokens);
        }
    }

    let total_tokens = totals.total_tokens();
    let total_sessions: u64 = by_provider.values().map(|p| p.sessions.len() as u64).sum();

    let providers: Vec<ProviderTotals> = by_provider
        .into_iter()
        .map(|(provider, acc)| ProviderTotals {
            provider,
            cost_usd: acc.cost_usd,
            total_tokens: acc.total_tokens,
            records: acc.records,
            sessions: acc.sessions.len() as u64,
            cost_share: if cost_usd > 0.0 {
                acc.cost_usd / cost_usd
            } else {
                0.0
            },
            token_share: if total_tokens > 0 {
                acc.total_tokens as f64 / total_tokens as f64
            } else {
                0.0
            },
        })
        .collect();

    let mut models: Vec<ModelTotals> = by_model
        .into_values()
        .map(|acc| {
            let m_tokens = acc.tokens.total_tokens();
            ModelTotals {
                model: acc.model.to_string(),
                provider: acc.provider,
                cost_usd: acc.cost_usd,
                total_tokens: m_tokens,
                tokens: acc.tokens,
                records: acc.records,
                unpriced_records: acc.unpriced_records,
                unpriced_tokens: acc.unpriced_tokens,
                cost_share: if cost_usd > 0.0 {
                    acc.cost_usd / cost_usd
                } else {
                    0.0
                },
                token_share: if total_tokens > 0 {
                    m_tokens as f64 / total_tokens as f64
                } else {
                    0.0
                },
            }
        })
        .collect();
    models.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.total_tokens.cmp(&a.total_tokens))
            .then_with(|| a.model.cmp(&b.model))
            .then_with(|| a.provider.cmp(&b.provider))
    });

    let home_dir = dirs::home_dir();
    let home_str = home_dir.as_deref().and_then(|p| p.to_str());

    let mut basename_counts: FxHashMap<&str, usize> = FxHashMap::default();
    for &pk in by_project.keys() {
        if pk == UNASSIGNED_PROJECT_KEY {
            continue;
        }
        let base = Path::new(pk)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(pk);
        *basename_counts.entry(base).or_insert(0) += 1;
    }

    let mut projects: Vec<ProjectTotals> = by_project
        .into_values()
        .map(|acc| {
            let p_tokens = acc.tokens.total_tokens();
            let (display_name, display_path) = if acc.project_key == UNASSIGNED_PROJECT_KEY {
                ("Unassigned".to_string(), None)
            } else {
                let path = Path::new(acc.project_key);
                let base = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(acc.project_key);
                let parent = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty());
                let collides = basename_counts.get(base).copied().unwrap_or(0) > 1;
                let name = match (collides, parent) {
                    (true, Some(p)) => format!("{p}/{base}"),
                    _ => base.to_string(),
                };
                (name, Some(shorten_home_path(acc.project_key, home_str)))
            };

            let mut providers_vec: Vec<(UsageProviderKind, u64)> =
                acc.provider_tokens.into_iter().collect();
            providers_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            ProjectTotals {
                project_key: acc.project_key.to_string(),
                display_name,
                display_path,
                providers: providers_vec.into_iter().map(|(p, _)| p).collect(),
                cost_usd: acc.cost_usd,
                total_tokens: p_tokens,
                tokens: acc.tokens,
                records: acc.records,
                sessions: acc.sessions.len() as u64,
                cost_share: if cost_usd > 0.0 {
                    acc.cost_usd / cost_usd
                } else {
                    0.0
                },
                token_share: if total_tokens > 0 {
                    p_tokens as f64 / total_tokens as f64
                } else {
                    0.0
                },
            }
        })
        .collect();
    projects.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.total_tokens.cmp(&a.total_tokens))
            .then_with(|| a.display_name.cmp(&b.display_name))
            .then_with(|| a.project_key.cmp(&b.project_key))
    });

    let daily: Vec<DailyTotals> = by_day
        .into_iter()
        .map(|(day, (c, t, bp))| DailyTotals {
            day: day.to_string(),
            cost_usd: c,
            total_tokens: t,
            by_provider: bp,
        })
        .collect();

    let hourly: Vec<HourlyTotals> = by_hour
        .into_iter()
        .map(|(hour_start_ms, (c, t, bp))| HourlyTotals {
            hour_start_ms,
            cost_usd: c,
            total_tokens: t,
            by_provider: bp,
        })
        .collect();

    MergedUsage {
        cost_usd,
        totals,
        total_tokens,
        records,
        sessions: total_sessions,
        providers,
        models,
        projects,
        daily,
        hourly,
        cost_quality,
        category_cost,
        speed_cost,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::format::make_window;
    use crate::usage::types::WindowPreset;

    #[test]
    fn dedupes_claude_streaming_copies_by_max() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let window = make_window(WindowPreset::Days7, now_ms, None, None, None);
        let rates = RateTable::built_in_fallback();
        let r1 = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: now_ms - 10_000,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: "s1".into(),
            project: Some("/Users/dev/app".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 100,
                cached_input_tokens: 500,
                cache_creation_tokens: 0,
                output_tokens: 20,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: Some("m1:r1".into()),
        };
        let mut r2 = r1.clone();
        r2.totals.output_tokens = 250;
        r2.totals.cached_input_tokens = 1200;

        let mut resolver = ProjectRootResolver::pure();
        let buckets = aggregate_records(
            &[r1, r2],
            &window,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let merged = merge_buckets(&buckets, &BTreeSet::new(), |_| true);
        assert_eq!(merged.records, 1);
        assert_eq!(merged.totals.output_tokens, 250);
        assert_eq!(merged.totals.cached_input_tokens, 1200);
        assert_eq!(merged.sessions, 1);
        assert_eq!(merged.projects.len(), 1);
        assert_eq!(merged.projects[0].display_name, "app");
    }

    #[test]
    fn groups_projects_with_basename_disambiguation_and_unassigned() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let window = make_window(WindowPreset::Days7, now_ms, None, None, None);
        let rates = RateTable::built_in_fallback();

        let mk = |project: Option<&str>, cost: f64, sid: &str| UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: now_ms - 5_000,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: sid.into(),
            project: project.map(str::to_string),
            totals: UsageTokenTotals {
                uncached_input_tokens: 1000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 200,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(cost),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };

        let records = vec![
            mk(Some("/Users/alice/dev/app"), 50.0, "s1"),
            mk(Some("/Users/alice/work/app"), 30.0, "s2"),
            mk(Some("/Users/alice/dev/billing"), 20.0, "s3"),
            mk(None, 5.0, "s4"),
        ];

        let mut resolver = ProjectRootResolver::pure();
        let buckets = aggregate_records(
            &records,
            &window,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let merged = merge_buckets(&buckets, &BTreeSet::new(), |_| true);
        assert_eq!(merged.projects.len(), 4);
        assert_eq!(merged.projects[0].display_name, "dev/app");
        assert_eq!(merged.projects[1].display_name, "work/app");
        assert_eq!(merged.projects[2].display_name, "billing");
        assert_eq!(merged.projects[3].display_name, "Unassigned");
        assert_eq!(merged.projects[3].project_key, UNASSIGNED_PROJECT_KEY);
    }

    #[test]
    fn aggregates_weekly_and_monthly_resolutions() {
        use chrono::{NaiveDate, TimeZone, Utc};
        let ts_a = Utc
            .from_utc_datetime(
                &NaiveDate::from_ymd_opt(2026, 8, 12)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            )
            .timestamp_millis();
        let ts_b = Utc
            .from_utc_datetime(
                &NaiveDate::from_ymd_opt(2026, 8, 14)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            )
            .timestamp_millis();
        let ts_now = Utc
            .from_utc_datetime(
                &NaiveDate::from_ymd_opt(2026, 11, 20)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            )
            .timestamp_millis();

        let mk = |ts: i64| UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: ts,
            model: "gpt-6.2-astra".into(),
            rate_model: None,
            session_id: "s1".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 100,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 50,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(1.0),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };

        let rates = RateTable::built_in_fallback();
        let mut resolver = ProjectRootResolver::pure();
        let win_6m = make_window(WindowPreset::Months6, ts_now, None, None, None);
        assert_eq!(win_6m.resolution, ChartResolution::Week);
        let b_6m = aggregate_records(
            &[mk(ts_a), mk(ts_b)],
            &win_6m,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let m_6m = merge_buckets(&b_6m, &BTreeSet::new(), |_| true);
        assert_eq!(m_6m.daily.len(), 1);
        assert_eq!(m_6m.daily[0].day, "2026-08-10");
        assert_eq!(m_6m.daily[0].total_tokens, 300);

        let win_all = make_window(WindowPreset::AllTime, ts_now, Some(ts_a), None, None);
        let b_all = aggregate_records(
            &[mk(ts_a), mk(ts_b)],
            &win_all,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let m_all = merge_buckets(&b_all, &BTreeSet::new(), |_| true);
        assert_eq!(m_all.total_tokens, 300);
    }

    #[test]
    fn culls_out_of_window_records_and_collapses_dot_dir_descendants() {
        let now_ms = chrono::Utc
            .with_ymd_and_hms(2026, 11, 20, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let window = make_window(WindowPreset::Days7, now_ms, None, None, None);
        let rates = RateTable::built_in_fallback();
        let mut resolver =
            ProjectRootResolver::with_home(Some(std::path::PathBuf::from("/Users/alice")), false);

        let old_ts = now_ms - 40 * 86_400_000;
        let in_win_ts = now_ms - 10_000;
        let mk = |ts: i64, proj: &str, sid: &str| UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: ts,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: sid.into(),
            project: Some(proj.into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 100,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 50,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(2.0),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };

        let records = vec![
            mk(old_ts, "/Users/alice/dev/wave-rewrite", "s0"),
            mk(in_win_ts, "/Users/alice/dev/wave-rewrite", "s1"),
            mk(
                in_win_ts,
                "/Users/alice/dev/wave-rewrite/.audit/demo-refactor/board",
                "s2",
            ),
            mk(
                in_win_ts,
                "/Users/alice/dev/wave-rewrite/.claude/worktrees/docs/foo",
                "s3",
            ),
        ];

        let buckets = aggregate_records(
            &records,
            &window,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let merged = merge_buckets(&buckets, &BTreeSet::new(), |_| true);
        assert_eq!(merged.records, 3);
        assert_eq!(merged.projects.len(), 1);
        assert_eq!(merged.projects[0].display_name, "wave-rewrite");
        assert_eq!(merged.projects[0].sessions, 3);
        assert!((merged.projects[0].cost_usd - 6.0).abs() < 1e-9);
    }

    #[test]
    fn resolves_aliases_and_breaks_cycles() {
        let mut raw = BTreeMap::new();
        raw.insert("a".into(), "b".into());
        raw.insert("b".into(), "c".into());
        raw.insert("x".into(), "y".into());
        raw.insert("y".into(), "x".into());
        let resolved = resolve_model_aliases(&raw);
        assert_eq!(resolved.get("a").map(String::as_str), Some("c"));
        assert_eq!(resolved.get("b").map(String::as_str), Some("c"));
        assert!(!resolved.contains_key("x"));
        assert!(!resolved.contains_key("y"));
    }

    #[test]
    fn dedupe_is_scoped_per_provider_backfills_metadata_and_keeps_alias_override() {
        let now_ms = chrono::Utc
            .with_ymd_and_hms(2026, 11, 20, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let window = make_window(WindowPreset::Days7, now_ms, None, None, None);
        let rates = RateTable::built_in_fallback();

        let mut aliases_raw = BTreeMap::new();
        aliases_raw.insert("custom-src".into(), "claude-opus-4-6".into());
        let aliases = resolve_model_aliases(&aliases_raw);

        let mut overrides_raw = BTreeMap::new();
        overrides_raw.insert(
            "custom-src".into(),
            crate::usage::settings::ModelPriceOverride {
                input_per_million: 100.0,
                output_per_million: 200.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
            },
        );
        let overrides = RateTable::from_overrides(&overrides_raw);

        let records = vec![
            // First copy missing project and session_id, second copy supplies them
            UsageRecord {
                provider: UsageProviderKind::Claude,
                timestamp_ms: now_ms - 5_000,
                model: "custom-src".into(),
                rate_model: None,
                session_id: String::new(),
                project: None,
                totals: UsageTokenTotals {
                    uncached_input_tokens: 500_000,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                },
                cache_creation_1h_tokens: 0,
                reported_cost_usd: None,
                speed: UsageSpeed::Standard,
                dedupe_key: Some("shared-id".into()),
            },
            UsageRecord {
                provider: UsageProviderKind::Claude,
                timestamp_ms: now_ms - 4_000,
                model: "custom-src".into(),
                rate_model: None,
                session_id: "s-shared".into(),
                project: Some("/Users/dev/app".into()),
                totals: UsageTokenTotals {
                    uncached_input_tokens: 1_000_000,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                },
                cache_creation_1h_tokens: 0,
                reported_cost_usd: None,
                speed: UsageSpeed::Standard,
                dedupe_key: Some("shared-id".into()),
            },
            // Different provider with the exact same dedupe_key and same session_id in the same project
            UsageRecord {
                provider: UsageProviderKind::Codex,
                timestamp_ms: now_ms - 3_000,
                model: "claude-opus-4-6".into(),
                rate_model: None,
                session_id: "s-shared".into(),
                project: Some("/Users/dev/app".into()),
                totals: UsageTokenTotals {
                    uncached_input_tokens: 1_000_000,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                },
                cache_creation_1h_tokens: 0,
                reported_cost_usd: None,
                speed: UsageSpeed::Standard,
                dedupe_key: Some("shared-id".into()),
            },
        ];

        let mut resolver = ProjectRootResolver::pure();
        let buckets = aggregate_records(
            &records,
            &window,
            &rates,
            Some(&overrides),
            &aliases,
            &mut resolver,
        );
        let merged = merge_buckets(&buckets, &BTreeSet::new(), |_| true);

        // Both providers survived despite identical dedupe_key
        assert_eq!(merged.records, 2);
        // Project session count matches global session count (1 per provider = 2)
        assert_eq!(merged.sessions, 2);
        assert_eq!(merged.projects.len(), 1);
        assert_eq!(merged.projects[0].display_name, "app");
        assert_eq!(merged.projects[0].sessions, 2);
        // Claude aliased record used custom-src override ($100), Codex direct record used fallback ($5)
        let claude_cost = merged
            .provider_totals(UsageProviderKind::Claude)
            .unwrap()
            .cost_usd;
        let codex_cost = merged
            .provider_totals(UsageProviderKind::Codex)
            .unwrap()
            .cost_usd;
        assert!((claude_cost - 100.0).abs() < 1e-9);
        assert!((codex_cost - 5.0).abs() < 1e-9);
    }

    #[test]
    fn model_and_project_sorts_break_ties_deterministically() {
        let now_ms = chrono::Utc
            .with_ymd_and_hms(2026, 11, 20, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let window = make_window(WindowPreset::Days7, now_ms, None, None, None);
        let rates = RateTable::built_in_fallback();
        let mk = |provider: UsageProviderKind, proj: &str| UsageRecord {
            provider,
            timestamp_ms: now_ms - 1_000,
            model: "same-model".into(),
            rate_model: None,
            session_id: "s1".into(),
            project: Some(proj.into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(1.0),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };
        let records = vec![
            mk(UsageProviderKind::Codex, "/a/shared/app"),
            mk(UsageProviderKind::Claude, "/b/shared/app"),
        ];
        let mut resolver = ProjectRootResolver::pure();
        let buckets = aggregate_records(
            &records,
            &window,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let merged = merge_buckets(&buckets, &BTreeSet::new(), |_| true);
        assert_eq!(merged.models[0].provider, UsageProviderKind::Claude);
        assert_eq!(merged.models[1].provider, UsageProviderKind::Codex);
        // Both projects have display_name "shared/app"; project_key breaks the tie
        assert_eq!(merged.projects[0].project_key, "/a/shared/app");
        assert_eq!(merged.projects[1].project_key, "/b/shared/app");
    }
}
