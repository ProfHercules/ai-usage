use chrono::{Duration, TimeZone, Utc};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::format::{HOUR_MS, LocalDayCache, parse_ymd, shorten_home_path};
use super::pricing::{
    CostSource, ModelRate, RateTable, price_and_savings_with_prompt_and_rate,
    price_and_savings_with_rate, resolve_effective_rate,
};
use super::project::ProjectRootResolver;
use super::providers::antigravity::antigravity_rate_model;
use super::types::{
    CategoryCost, ChartResolution, CostQuality, DailyTotals, HourlyTotals, MergedUsage,
    ModelTotals, PeriodProviderValue, ProjectTotals, ProviderTotals, SpeedCost,
    UNASSIGNED_PROJECT_KEY, UsageBucket, UsageProviderKind, UsageRecord, UsageSpeed,
    UsageTokenTotals, UsageWindow, saturating_add_f64,
};
use super::{FxHashMap, FxHashSet};

#[inline]
fn fast_trim(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return s;
    }
    if bytes[0] > b' '
        && bytes[bytes.len() - 1] > b' '
        && bytes[0] < 0x80
        && bytes[bytes.len() - 1] < 0x80
    {
        return s;
    }
    s.trim()
}

fn cached_home_dir() -> Option<&'static Path> {
    static HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOME.get_or_init(dirs::home_dir).as_deref()
}

pub fn resolve_model_aliases(aliases: &BTreeMap<String, String>) -> HashMap<String, String> {
    let mut normalized: HashMap<String, (String, String)> = HashMap::new();
    for (k, v) in aliases {
        let k_trim = k.trim();
        let v_trim = v.trim();
        if k_trim.is_empty() || v_trim.is_empty() {
            continue;
        }
        let k_norm = k_trim.to_ascii_lowercase();
        let v_norm = v_trim.to_ascii_lowercase();
        if k_trim == k_norm || !normalized.contains_key(&k_norm) {
            normalized.insert(k_norm, (v_trim.to_string(), v_norm));
        }
    }

    let mut memo: HashMap<String, Option<String>> = HashMap::new();
    let keys: Vec<String> = normalized.keys().cloned().collect();
    for model in keys {
        if memo.contains_key(&model) {
            continue;
        }
        let mut path: Vec<String> = Vec::new();
        let mut cur_norm = model;
        let mut cur_display: Option<String> = None;
        while let Some((next_disp, next_norm)) = normalized.get(&cur_norm)
            && !memo.contains_key(&cur_norm)
        {
            path.push(cur_norm.clone());
            memo.insert(cur_norm, None);
            cur_display = Some(next_disp.clone());
            cur_norm = next_norm.clone();
        }
        let terminal = if normalized.contains_key(&cur_norm) {
            memo.get(&cur_norm).cloned().flatten()
        } else {
            cur_display
        };
        for alias in path {
            memo.insert(alias, terminal.clone());
        }
    }
    let mut resolved = HashMap::new();
    for (k, v) in memo {
        if let Some(target) = v {
            resolved.insert(k, target);
        }
    }
    resolved
}

fn valid_reported_cost(cost: Option<f64>) -> Option<f64> {
    cost.filter(|v| v.is_finite() && (0.0..=super::pricing::MAX_REPORTED_COST_USD).contains(v))
}

const NONE_IDX: u32 = u32::MAX;

struct StringPool {
    values: Vec<String>,
    index: FxHashMap<String, u32>,
    last_id: u32,
}

impl Default for StringPool {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            index: FxHashMap::default(),
            last_id: NONE_IDX,
        }
    }
}

impl StringPool {
    #[inline]
    fn intern(&mut self, s: &str) -> u32 {
        if self.last_id != NONE_IDX && self.values[self.last_id as usize] == s {
            return self.last_id;
        }
        let id = if let Some(&id) = self.index.get(s) {
            id
        } else {
            let id = self.values.len() as u32;
            self.values.push(s.to_string());
            self.index.insert(s.to_string(), id);
            id
        };
        self.last_id = id;
        id
    }

    #[inline]
    fn get(&self, id: u32) -> &str {
        &self.values[id as usize]
    }
}

struct BorrowedPool<'a> {
    values: Vec<&'a str>,
    index: FxHashMap<&'a str, u32>,
    last_id: u32,
}

impl<'a> Default for BorrowedPool<'a> {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            index: FxHashMap::default(),
            last_id: NONE_IDX,
        }
    }
}

impl<'a> BorrowedPool<'a> {
    #[inline]
    fn intern(&mut self, s: &'a str) -> u32 {
        if self.last_id != NONE_IDX && self.values[self.last_id as usize] == s {
            return self.last_id;
        }
        let id = if let Some(&id) = self.index.get(s) {
            id
        } else {
            let id = self.values.len() as u32;
            self.values.push(s);
            self.index.insert(s, id);
            id
        };
        self.last_id = id;
        id
    }

    #[inline]
    fn get(&self, id: u32) -> &'a str {
        self.values[id as usize]
    }
}

enum SmallSessionIds {
    Inline { ids: [u32; 4], len: u8 },
    Set(FxHashSet<u32>),
}

impl Default for SmallSessionIds {
    #[inline]
    fn default() -> Self {
        Self::Inline {
            ids: [0; 4],
            len: 0,
        }
    }
}

impl SmallSessionIds {
    #[inline]
    fn insert(&mut self, id: u32) {
        match self {
            Self::Inline { ids, len } => {
                let n = *len as usize;
                for &existing in &ids[..n] {
                    if existing == id {
                        return;
                    }
                }
                if n < 4 {
                    ids[n] = id;
                    *len = (n + 1) as u8;
                } else {
                    let mut set = FxHashSet::with_capacity_and_hasher(8, Default::default());
                    for &existing in ids.iter() {
                        set.insert(existing);
                    }
                    set.insert(id);
                    *self = Self::Set(set);
                }
            }
            Self::Set(set) => {
                set.insert(id);
            }
        }
    }

    fn to_strings(&self, pool: &BorrowedPool<'_>) -> Vec<String> {
        match self {
            Self::Inline { ids, len } => ids[..*len as usize]
                .iter()
                .map(|&id| pool.get(id).to_string())
                .collect(),
            Self::Set(set) => set.iter().map(|&id| pool.get(id).to_string()).collect(),
        }
    }
}

#[inline]
fn speed_rank(speed: UsageSpeed) -> u8 {
    match speed {
        UsageSpeed::Standard => 0,
        UsageSpeed::Fast => 1,
        UsageSpeed::Ultrafast => 2,
    }
}

#[derive(Clone, Copy)]
struct CompactRecord {
    provider: UsageProviderKind,
    timestamp_ms: i64,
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
    period_idx: u32,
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
    sessions: SmallSessionIds,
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

    const _: () = assert!(UsageProviderKind::LOCAL_SCANNED.len() <= 8);
    let has_bounds = coarse_min_ms != i64::MIN || coarse_max_ms != i64::MAX;
    let mut oc_id_to_idx: FxHashMap<&str, u32> = FxHashMap::default();
    let mut oc_uf_parent: Vec<u32> = Vec::new();
    let mut oc_uf_min_id: Vec<&str> = Vec::new();
    let mut in_win_total = 0usize;
    let mut in_win_dedupe = 0usize;
    let mut in_win_keyed_mask = 0u8;
    let mut out_of_win_keyed_mask = 0u8;
    for raw in records {
        if raw.provider == UsageProviderKind::OpenCode
            && let Some(ref key) = raw.dedupe_key
            && key.contains('\x1f')
        {
            let mut parts = key.split('\x1f');
            if let Some(first) = parts.next() {
                let first_id = first.strip_prefix("opencode:").unwrap_or(first);
                if !first_id.is_empty() {
                    let first_idx = *oc_id_to_idx.entry(first_id).or_insert_with(|| {
                        let idx = oc_uf_parent.len() as u32;
                        oc_uf_parent.push(idx);
                        oc_uf_min_id.push(first_id);
                        idx
                    });
                    for alias_id in parts {
                        if alias_id.is_empty() {
                            continue;
                        }
                        let alias_idx = *oc_id_to_idx.entry(alias_id).or_insert_with(|| {
                            let idx = oc_uf_parent.len() as u32;
                            oc_uf_parent.push(idx);
                            oc_uf_min_id.push(alias_id);
                            idx
                        });
                        let mut ra = first_idx;
                        while oc_uf_parent[ra as usize] != ra {
                            let p = oc_uf_parent[ra as usize];
                            oc_uf_parent[ra as usize] = oc_uf_parent[p as usize];
                            ra = p;
                        }
                        let mut rb = alias_idx;
                        while oc_uf_parent[rb as usize] != rb {
                            let p = oc_uf_parent[rb as usize];
                            oc_uf_parent[rb as usize] = oc_uf_parent[p as usize];
                            rb = p;
                        }
                        if ra != rb {
                            oc_uf_parent[rb as usize] = ra;
                            if oc_uf_min_id[rb as usize] < oc_uf_min_id[ra as usize] {
                                oc_uf_min_id[ra as usize] = oc_uf_min_id[rb as usize];
                            }
                        }
                    }
                }
            }
        }
        let in_coarse = raw.timestamp_ms >= coarse_min_ms && raw.timestamp_ms < coarse_max_ms;
        if raw.dedupe_key.is_some() {
            let pbit = 1u8 << (raw.provider as u8);
            if in_coarse {
                in_win_total += 1;
                in_win_dedupe += 1;
                in_win_keyed_mask |= pbit;
            } else {
                out_of_win_keyed_mask |= pbit;
            }
        } else if in_coarse {
            in_win_total += 1;
        }
    }
    if in_win_total == 0 {
        return Vec::new();
    }

    let oc_alias_to_canon: FxHashMap<&str, &str> = if oc_id_to_idx.is_empty() {
        FxHashMap::default()
    } else {
        let mut map = FxHashMap::with_capacity_and_hasher(oc_id_to_idx.len(), Default::default());
        for (&id, &idx) in &oc_id_to_idx {
            let mut r = idx;
            while oc_uf_parent[r as usize] != r {
                r = oc_uf_parent[r as usize];
            }
            map.insert(id, oc_uf_min_id[r as usize]);
        }
        map
    };

    fn resolve_dedupe_key<'a>(
        prov: UsageProviderKind,
        raw_key: &'a str,
        aliases: &FxHashMap<&'a str, &'a str>,
    ) -> &'a str {
        if prov == UsageProviderKind::OpenCode {
            let base = raw_key.split('\x1f').next().unwrap_or(raw_key);
            if aliases.is_empty() {
                return base;
            }
            let id = base.strip_prefix("opencode:").unwrap_or(base);
            aliases.get(id).copied().unwrap_or(id)
        } else {
            raw_key
        }
    }
    let normalize_dedupe_key =
        |prov: UsageProviderKind, raw_key| resolve_dedupe_key(prov, raw_key, &oc_alias_to_canon);

    let overlap_mask = if has_bounds {
        in_win_keyed_mask & out_of_win_keyed_mask
    } else {
        0
    };
    const BLOOM_WORDS: usize = 2048;
    const BLOOM_MASK: usize = (BLOOM_WORDS * 64) - 1;
    let mut bloom = [0u64; BLOOM_WORDS];

    let mut buckets: FxHashMap<BucketKey, MutableBucket> = FxHashMap::with_capacity_and_hasher(
        (in_win_total / 8).clamp(16, 16384),
        Default::default(),
    );
    let mut seen: FxHashMap<(UsageProviderKind, &str), (u32, CompactRecord)> = if in_win_dedupe > 0
    {
        FxHashMap::with_capacity_and_hasher(in_win_dedupe, Default::default())
    } else {
        FxHashMap::default()
    };
    let mut day_cache = LocalDayCache::default();
    let mut day_in_window: Vec<u8> = Vec::new();

    let mut model_pool = StringPool::default();
    let mut proj_pool = StringPool::default();
    let mut sess_pool = BorrowedPool::default();
    let mut raw_proj_map: FxHashMap<&str, u32> = FxHashMap::default();
    let mut last_raw_proj: Option<(&str, u32)> = None;
    let mut rate_memo: FxHashMap<RateCacheKey, (Option<&ModelRate>, bool)> = FxHashMap::default();

    let mut alias_targets: FxHashMap<String, (u32, u32, u32)> = FxHashMap::default();
    let mut alias_lookup_buf = String::new();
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
            alias_targets.insert(src.trim().to_ascii_lowercase(), (dst_idx, ag_rm, pi_rm));
        }
    }

    let resolution = window.resolution;
    let since_day = window.since_day.as_str();
    let until_day = window.until_day.as_str();

    let mut classify_period = |ts_ms: i64| -> Option<(u32, Option<i64>)> {
        if ts_ms < coarse_min_ms || ts_ms >= coarse_max_ms {
            return None;
        }
        if let Some((since_ms, until_ms)) = hourly_bounds {
            if ts_ms < since_ms || ts_ms >= until_ms {
                return None;
            }
            let hour_idx = (ts_ms - since_ms).div_euclid(HOUR_MS);
            let h_start = since_ms + hour_idx * HOUR_MS;
            Some((day_cache.day_idx_for_ms(h_start), Some(h_start)))
        } else {
            let d_idx = day_cache.day_idx_for_ms(ts_ms);
            let d_pos = d_idx as usize;
            if d_pos >= day_in_window.len() {
                day_in_window.resize(d_pos + 1, 0);
            }
            let flag = day_in_window[d_pos];
            let inside = if flag != 0 {
                flag == 2
            } else {
                let actual_day = day_cache.day_str(d_idx);
                let ok = actual_day >= since_day && actual_day <= until_day;
                day_in_window[d_pos] = if ok { 2 } else { 1 };
                ok
            };
            if !inside {
                return None;
            }
            let p_idx = match resolution {
                ChartResolution::Hour | ChartResolution::Day => d_idx,
                ChartResolution::Week => day_cache.week_idx_for_day(d_idx),
                ChartResolution::Month => day_cache.month_idx_for_day(d_idx),
            };
            Some((p_idx, None))
        }
    };

    #[allow(clippy::too_many_arguments)]
    fn merge_deduped_record(
        provider: UsageProviderKind,
        held_proj: &mut u32,
        held: &mut CompactRecord,
        project_idx: u32,
        compact: CompactRecord,
        model_pool: &StringPool,
        proj_pool: &StringPool,
        sess_pool: &BorrowedPool<'_>,
    ) {
        let a = held.totals;
        let b = compact.totals;
        if provider == UsageProviderKind::Grok {
            if *held_proj == NONE_IDX && project_idx != NONE_IDX {
                *held_proj = project_idx;
            }
            if held.raw_model_idx == NONE_IDX
                && compact.raw_model_idx != NONE_IDX
                && compact.model_idx == held.model_idx
            {
                held.raw_model_idx = compact.raw_model_idx;
            }
            if held.session_idx == NONE_IDX && compact.session_idx != NONE_IDX {
                held.session_idx = compact.session_idx;
            }
            held.timestamp_ms = held.timestamp_ms.max(compact.timestamp_ms);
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
        } else if provider == UsageProviderKind::OpenCode {
            let a_tot = a.total_tokens();
            let b_tot = b.total_tokens();
            let a_cost = valid_reported_cost(held.reported_cost_usd);
            let b_cost = valid_reported_cost(compact.reported_cost_usd);
            let same_pricing_inputs = a == b
                && held.model_idx == compact.model_idx
                && held.rate_model_idx == compact.rate_model_idx
                && held.speed == compact.speed
                && held.cache_creation_1h_tokens == compact.cache_creation_1h_tokens;
            let prefer_b = match b_tot.cmp(&a_tot) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Less => false,
                std::cmp::Ordering::Equal => match compact.timestamp_ms.cmp(&held.timestamp_ms) {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Less => false,
                    std::cmp::Ordering::Equal => match (a_cost, b_cost) {
                        (Some(ac), Some(bc)) if ac.total_cmp(&bc).is_ne() => {
                            bc.total_cmp(&ac).is_gt()
                        }
                        (None, Some(_)) => true,
                        (Some(_), None) => false,
                        _ => {
                            let a_key = (
                                model_pool.get(held.model_idx),
                                if held.rate_model_idx == NONE_IDX {
                                    ""
                                } else {
                                    model_pool.get(held.rate_model_idx)
                                },
                                if held.session_idx == NONE_IDX {
                                    ""
                                } else {
                                    sess_pool.get(held.session_idx)
                                },
                                if *held_proj == NONE_IDX {
                                    ""
                                } else {
                                    proj_pool.get(*held_proj)
                                },
                                a.uncached_input_tokens,
                                a.cached_input_tokens,
                                a.cache_creation_tokens,
                                a.output_tokens,
                                a.reasoning_tokens,
                                held.cache_creation_1h_tokens,
                                speed_rank(held.speed),
                            );
                            let b_key = (
                                model_pool.get(compact.model_idx),
                                if compact.rate_model_idx == NONE_IDX {
                                    ""
                                } else {
                                    model_pool.get(compact.rate_model_idx)
                                },
                                if compact.session_idx == NONE_IDX {
                                    ""
                                } else {
                                    sess_pool.get(compact.session_idx)
                                },
                                if project_idx == NONE_IDX {
                                    ""
                                } else {
                                    proj_pool.get(project_idx)
                                },
                                b.uncached_input_tokens,
                                b.cached_input_tokens,
                                b.cache_creation_tokens,
                                b.output_tokens,
                                b.reasoning_tokens,
                                compact.cache_creation_1h_tokens,
                                speed_rank(compact.speed),
                            );
                            b_key > a_key
                        }
                    },
                },
            };
            if prefer_b {
                let fallback_sess = held.session_idx;
                let fallback_cost = a_cost;
                *held = compact;
                if held.session_idx == NONE_IDX {
                    held.session_idx = fallback_sess;
                }
                if same_pricing_inputs && b_cost.is_none() {
                    held.reported_cost_usd = fallback_cost;
                }
                if project_idx != NONE_IDX {
                    *held_proj = project_idx;
                }
            } else {
                if *held_proj == NONE_IDX && project_idx != NONE_IDX {
                    *held_proj = project_idx;
                }
                if held.session_idx == NONE_IDX && compact.session_idx != NONE_IDX {
                    held.session_idx = compact.session_idx;
                }
                if same_pricing_inputs && a_cost.is_none() {
                    held.reported_cost_usd = b_cost;
                }
            }
        } else {
            if *held_proj == NONE_IDX && project_idx != NONE_IDX {
                *held_proj = project_idx;
            }
            if held.raw_model_idx == NONE_IDX
                && compact.raw_model_idx != NONE_IDX
                && compact.model_idx == held.model_idx
            {
                held.raw_model_idx = compact.raw_model_idx;
            }
            if held.session_idx == NONE_IDX && compact.session_idx != NONE_IDX {
                held.session_idx = compact.session_idx;
            }
            held.timestamp_ms = held.timestamp_ms.max(compact.timestamp_ms);
            if speed_rank(compact.speed) > speed_rank(held.speed) {
                held.speed = compact.speed;
            }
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
    }

    for raw in records {
        if raw.timestamp_ms < coarse_min_ms || raw.timestamp_ms >= coarse_max_ms {
            continue;
        }
        let non_dedup_period = if raw.dedupe_key.is_some() {
            None
        } else {
            match classify_period(raw.timestamp_ms) {
                Some(p) => Some(p),
                None => continue,
            }
        };

        let project_idx = match raw.project.as_deref() {
            Some(raw_p) => {
                if let Some((prev_p, prev_id)) = last_raw_proj
                    && prev_p == raw_p
                {
                    prev_id
                } else {
                    let trimmed = fast_trim(raw_p);
                    let id = if trimmed.is_empty() {
                        NONE_IDX
                    } else if let Some(&id) = raw_proj_map.get(trimmed) {
                        id
                    } else {
                        let resolved = project_resolver.resolve(trimmed);
                        let id = if resolved.is_empty() {
                            NONE_IDX
                        } else {
                            proj_pool.intern(&resolved)
                        };
                        raw_proj_map.insert(trimmed, id);
                        id
                    };
                    last_raw_proj = Some((raw_p, id));
                    id
                }
            }
            None => NONE_IDX,
        };

        let alias_hit = if has_aliases {
            let trimmed = fast_trim(&raw.model);
            if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
                alias_lookup_buf.clear();
                alias_lookup_buf.push_str(trimmed);
                alias_lookup_buf.make_ascii_lowercase();
                alias_targets.get(alias_lookup_buf.as_str()).copied()
            } else {
                alias_targets.get(trimmed).copied()
            }
        } else {
            None
        };
        let (model_idx, rate_model_idx, raw_model_idx) =
            if let Some((dst_idx, ag_rm, pi_rm)) = alias_hit {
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
            provider: raw.provider,
            timestamp_ms: raw.timestamp_ms,
            model_idx,
            rate_model_idx,
            raw_model_idx,
            session_idx,
            totals: raw.totals,
            cache_creation_1h_tokens: raw.cache_creation_1h_tokens,
            reported_cost_usd: raw.reported_cost_usd,
            speed: raw.speed,
        };

        if let Some(ref key) = raw.dedupe_key {
            let norm_key = normalize_dedupe_key(raw.provider, key.as_ref());
            if let Some((held_proj, held)) = seen.get_mut(&(raw.provider, norm_key)) {
                merge_deduped_record(
                    raw.provider,
                    held_proj,
                    held,
                    project_idx,
                    compact,
                    &model_pool,
                    &proj_pool,
                    &sess_pool,
                );
            } else {
                if ((1u8 << (raw.provider as u8)) & overlap_mask) != 0 {
                    let h = seen.hasher().hash_one((raw.provider, norm_key));
                    let b1 = (h as usize) & BLOOM_MASK;
                    let b2 = ((h >> 17) as usize) & BLOOM_MASK;
                    bloom[b1 >> 6] |= 1u64 << (b1 & 63);
                    bloom[b2 >> 6] |= 1u64 << (b2 & 63);
                }
                seen.insert((raw.provider, norm_key), (project_idx, compact));
            }
        } else if let Some((period_idx, hour_start_ms)) = non_dedup_period {
            let bkey = BucketKey {
                period_idx,
                hour_start_ms,
                provider: raw.provider,
                model_idx,
                project_idx,
            };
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

    if overlap_mask != 0 && !seen.is_empty() {
        for raw in records {
            if raw.timestamp_ms >= coarse_min_ms && raw.timestamp_ms < coarse_max_ms {
                continue;
            }
            if ((1u8 << (raw.provider as u8)) & overlap_mask) == 0 {
                continue;
            }
            let Some(ref key) = raw.dedupe_key else {
                continue;
            };
            let norm_key = normalize_dedupe_key(raw.provider, key.as_ref());
            let h = seen.hasher().hash_one((raw.provider, norm_key));
            let b1 = (h as usize) & BLOOM_MASK;
            let b2 = ((h >> 17) as usize) & BLOOM_MASK;
            if (bloom[b1 >> 6] & (1u64 << (b1 & 63))) == 0
                || (bloom[b2 >> 6] & (1u64 << (b2 & 63))) == 0
            {
                continue;
            }
            if !seen.contains_key(&(raw.provider, norm_key)) {
                continue;
            }

            let project_idx = match raw.project.as_deref() {
                Some(raw_p) => {
                    if let Some((prev_p, prev_id)) = last_raw_proj
                        && prev_p == raw_p
                    {
                        prev_id
                    } else {
                        let trimmed = fast_trim(raw_p);
                        let id = if trimmed.is_empty() {
                            NONE_IDX
                        } else if let Some(&id) = raw_proj_map.get(trimmed) {
                            id
                        } else {
                            let resolved = project_resolver.resolve(trimmed);
                            let id = if resolved.is_empty() {
                                NONE_IDX
                            } else {
                                proj_pool.intern(&resolved)
                            };
                            raw_proj_map.insert(trimmed, id);
                            id
                        };
                        last_raw_proj = Some((raw_p, id));
                        id
                    }
                }
                None => NONE_IDX,
            };
            let alias_hit = if has_aliases {
                let trimmed = fast_trim(&raw.model);
                if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
                    alias_lookup_buf.clear();
                    alias_lookup_buf.push_str(trimmed);
                    alias_lookup_buf.make_ascii_lowercase();
                    alias_targets.get(alias_lookup_buf.as_str()).copied()
                } else {
                    alias_targets.get(trimmed).copied()
                }
            } else {
                None
            };
            let (model_idx, rate_model_idx, raw_model_idx) =
                if let Some((dst_idx, ag_rm, pi_rm)) = alias_hit {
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
                provider: raw.provider,
                timestamp_ms: raw.timestamp_ms,
                model_idx,
                rate_model_idx,
                raw_model_idx,
                session_idx,
                totals: raw.totals,
                cache_creation_1h_tokens: raw.cache_creation_1h_tokens,
                reported_cost_usd: raw.reported_cost_usd,
                speed: raw.speed,
            };
            if let Some((held_proj, held)) = seen.get_mut(&(raw.provider, norm_key)) {
                merge_deduped_record(
                    raw.provider,
                    held_proj,
                    held,
                    project_idx,
                    compact,
                    &model_pool,
                    &proj_pool,
                    &sess_pool,
                );
            }
        }
    }

    for (project_idx, rec) in seen.into_values() {
        let Some((period_idx, hour_start_ms)) = classify_period(rec.timestamp_ms) else {
            continue;
        };
        let bkey = BucketKey {
            period_idx,
            hour_start_ms,
            provider: rec.provider,
            model_idx: rec.model_idx,
            project_idx,
        };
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
        .map(|(k, b)| {
            let day = match resolution {
                ChartResolution::Hour | ChartResolution::Day => day_cache.day_str(k.period_idx),
                ChartResolution::Week => day_cache.week_str(k.period_idx),
                ChartResolution::Month => day_cache.month_str(k.period_idx),
            };
            UsageBucket {
                day: day.to_string(),
                hour_start_ms: k.hour_start_ms,
                provider: k.provider,
                model: model_pool.get(k.model_idx).to_string(),
                project: (k.project_idx != NONE_IDX)
                    .then(|| proj_pool.get(k.project_idx).to_string()),
                totals: b.totals,
                cost_usd: b.cost_usd,
                cache_savings_usd: b.cache_savings_usd,
                category_cost: b.category_cost,
                speed_cost: b.speed_cost,
                records: b.records,
                unpriced_records: b.unpriced_records,
                unpriced_tokens: b.unpriced_tokens,
                provider_reported_records: b.provider_reported_records,
                sessions: b.sessions.to_strings(&sess_pool),
            }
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
        sessions: SmallSessionIds::default(),
    });

    bucket.totals.add_assign(rec.totals);
    saturating_add_f64(&mut bucket.cost_usd, priced.cost_usd);
    saturating_add_f64(&mut bucket.cache_savings_usd, savings);
    match priced.category_cost_usd {
        Some(cat) => bucket.category_cost.add_assign(cat),
        None => saturating_add_f64(&mut bucket.category_cost.unsplit, priced.cost_usd),
    }
    match rec.speed {
        UsageSpeed::Standard => {
            saturating_add_f64(&mut bucket.speed_cost.standard, priced.cost_usd)
        }
        UsageSpeed::Fast => saturating_add_f64(&mut bucket.speed_cost.fast, priced.cost_usd),
        UsageSpeed::Ultrafast => {
            saturating_add_f64(&mut bucket.speed_cost.ultrafast, priced.cost_usd)
        }
    }
    saturating_add_f64(&mut bucket.speed_cost.premium, priced.speed_premium_usd);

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
        saturating_add_f64(&mut cost_usd, bucket.cost_usd);
        records += bucket.records;
        category_cost.add_assign(bucket.category_cost);
        speed_cost.add_assign(bucket.speed_cost);

        saturating_add_f64(
            &mut cost_quality.cache_savings_usd,
            bucket.cache_savings_usd,
        );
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
        saturating_add_f64(&mut prov.cost_usd, bucket.cost_usd);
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
        saturating_add_f64(&mut m_acc.cost_usd, bucket.cost_usd);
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
        saturating_add_f64(&mut p_acc.cost_usd, bucket.cost_usd);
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
        saturating_add_f64(&mut d_entry.0, bucket.cost_usd);
        d_entry.1 = d_entry.1.saturating_add(b_tokens);
        let d_prov = d_entry.2.entry(bucket.provider).or_default();
        saturating_add_f64(&mut d_prov.cost_usd, bucket.cost_usd);
        d_prov.total_tokens = d_prov.total_tokens.saturating_add(b_tokens);

        if let Some(hour_ms) = bucket.hour_start_ms {
            let h_entry = by_hour
                .entry(hour_ms)
                .or_insert_with(|| (0.0, 0, BTreeMap::new()));
            saturating_add_f64(&mut h_entry.0, bucket.cost_usd);
            h_entry.1 = h_entry.1.saturating_add(b_tokens);
            let h_prov = h_entry.2.entry(bucket.provider).or_default();
            saturating_add_f64(&mut h_prov.cost_usd, bucket.cost_usd);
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

    let home_str = cached_home_dir().and_then(|p| p.to_str());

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

pub const PROMPT_TIER_CAPS: &[u64] = &[
    32_000, 64_000, 100_000, 128_000, 200_000, 256_000, 272_000, 500_000, 1_000_000, 2_000_000,
];

#[inline]
pub fn prompt_tier_band(prompt_tokens: u64) -> u8 {
    PROMPT_TIER_CAPS.partition_point(|&cap| prompt_tokens > cap) as u8
}

#[inline]
pub fn prompt_band_representative(band: u8) -> u64 {
    if band == 0 {
        0
    } else {
        PROMPT_TIER_CAPS
            .get((band - 1) as usize)
            .copied()
            .unwrap_or(2_000_000)
            .saturating_add(1)
    }
}

#[inline]
fn hash_session_id(s: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

pub(crate) fn merge_usage_records(
    provider: UsageProviderKind,
    held: &mut UsageRecord,
    incoming: UsageRecord,
) {
    let a = held.totals;
    let b = incoming.totals;
    if provider == UsageProviderKind::Grok {
        if held.project.is_none() && incoming.project.is_some() {
            held.project = incoming.project;
        }
        if held.session_id.is_empty() && !incoming.session_id.is_empty() {
            held.session_id = incoming.session_id;
        }
        held.timestamp_ms = held.timestamp_ms.max(incoming.timestamp_ms);
        held.reported_cost_usd = match (
            valid_reported_cost(held.reported_cost_usd),
            valid_reported_cost(incoming.reported_cost_usd),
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
    } else if provider == UsageProviderKind::OpenCode {
        let merged_dk = match (held.dedupe_key.as_deref(), incoming.dedupe_key.as_deref()) {
            (Some(ak), Some(bk)) if ak != bk => {
                let mut parts: Vec<&str> = Vec::new();
                for s in [ak, bk] {
                    for p in s.split('\x1f') {
                        if !p.is_empty() && !parts.contains(&p) {
                            parts.push(p);
                        }
                    }
                }
                Some(std::sync::Arc::from(parts.join("\x1f")))
            }
            (Some(_), _) => held.dedupe_key.clone(),
            (None, Some(_)) => incoming.dedupe_key.clone(),
            (None, None) => None,
        };
        let a_tot = a.total_tokens();
        let b_tot = b.total_tokens();
        let a_cost = valid_reported_cost(held.reported_cost_usd);
        let b_cost = valid_reported_cost(incoming.reported_cost_usd);
        let same_pricing_inputs = a == b
            && held.model == incoming.model
            && held.rate_model == incoming.rate_model
            && held.speed == incoming.speed
            && held.cache_creation_1h_tokens == incoming.cache_creation_1h_tokens;
        let prefer_b = match b_tot.cmp(&a_tot) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => match incoming.timestamp_ms.cmp(&held.timestamp_ms) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Less => false,
                std::cmp::Ordering::Equal => match (a_cost, b_cost) {
                    (Some(ac), Some(bc)) if ac.total_cmp(&bc).is_ne() => bc.total_cmp(&ac).is_gt(),
                    (None, Some(_)) => true,
                    (Some(_), None) => false,
                    _ => {
                        let a_key = (
                            held.model.as_ref(),
                            held.rate_model.as_deref().unwrap_or(""),
                            held.session_id.as_ref(),
                            held.project.as_deref().unwrap_or(""),
                            a.uncached_input_tokens,
                            a.cached_input_tokens,
                            a.cache_creation_tokens,
                            a.output_tokens,
                            a.reasoning_tokens,
                            held.cache_creation_1h_tokens,
                            speed_rank(held.speed),
                        );
                        let b_key = (
                            incoming.model.as_ref(),
                            incoming.rate_model.as_deref().unwrap_or(""),
                            incoming.session_id.as_ref(),
                            incoming.project.as_deref().unwrap_or(""),
                            b.uncached_input_tokens,
                            b.cached_input_tokens,
                            b.cache_creation_tokens,
                            b.output_tokens,
                            b.reasoning_tokens,
                            incoming.cache_creation_1h_tokens,
                            speed_rank(incoming.speed),
                        );
                        b_key > a_key
                    }
                },
            },
        };
        if prefer_b {
            let fallback_proj = held.project.clone();
            let fallback_sess = held.session_id.clone();
            *held = incoming;
            if held.project.is_none() {
                held.project = fallback_proj;
            }
            if held.session_id.is_empty() {
                held.session_id = fallback_sess;
            }
            if same_pricing_inputs && b_cost.is_none() {
                held.reported_cost_usd = a_cost;
            }
        } else {
            if held.project.is_none() && incoming.project.is_some() {
                held.project = incoming.project;
            }
            if held.session_id.is_empty() && !incoming.session_id.is_empty() {
                held.session_id = incoming.session_id;
            }
            if same_pricing_inputs && a_cost.is_none() {
                held.reported_cost_usd = b_cost;
            }
        }
        held.dedupe_key = merged_dk;
    } else {
        if held.project.is_none() && incoming.project.is_some() {
            held.project = incoming.project;
        }
        if held.session_id.is_empty() && !incoming.session_id.is_empty() {
            held.session_id = incoming.session_id;
        }
        held.timestamp_ms = held.timestamp_ms.max(incoming.timestamp_ms);
        if speed_rank(incoming.speed) > speed_rank(held.speed) {
            held.speed = incoming.speed;
        }
        held.reported_cost_usd = match (
            valid_reported_cost(held.reported_cost_usd),
            valid_reported_cost(incoming.reported_cost_usd),
        ) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (x, y) => x.or(y),
        };
        held.cache_creation_1h_tokens = held
            .cache_creation_1h_tokens
            .max(incoming.cache_creation_1h_tokens);
        held.totals = UsageTokenTotals {
            uncached_input_tokens: a.uncached_input_tokens.max(b.uncached_input_tokens),
            cached_input_tokens: a.cached_input_tokens.max(b.cached_input_tokens),
            cache_creation_tokens: a.cache_creation_tokens.max(b.cache_creation_tokens),
            output_tokens: a.output_tokens.max(b.output_tokens),
            reasoning_tokens: a.reasoning_tokens.max(b.reasoning_tokens),
        };
    }
}

pub(crate) fn dedupe_file_records(provider: UsageProviderKind, records: &mut Vec<UsageRecord>) {
    if records.len() < 2 || provider == UsageProviderKind::OpenCode {
        return;
    }
    let has_any_key = records.iter().any(|r| r.dedupe_key.is_some());
    if !has_any_key {
        return;
    }
    let input = std::mem::take(records);
    let mut out: Vec<UsageRecord> = Vec::with_capacity(input.len());
    let mut idx_by_key: FxHashMap<std::sync::Arc<str>, usize> = FxHashMap::default();
    for rec in input {
        if let Some(ref dk) = rec.dedupe_key {
            if let Some(&pos) = idx_by_key.get(dk) {
                merge_usage_records(provider, &mut out[pos], rec);
            } else {
                let pos = out.len();
                idx_by_key.insert(std::sync::Arc::clone(dk), pos);
                out.push(rec);
            }
        } else {
            out.push(rec);
        }
    }
    out.shrink_to_fit();
    *records = out;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RollupCellKey {
    time_key: i64,
    provider: UsageProviderKind,
    speed: UsageSpeed,
    prompt_band: u8,
    reported_mode: u8,
    model_idx: u32,
    rate_model_idx: u32,
    project_idx: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct RollupCell {
    pub time_key: i64,
    pub provider: UsageProviderKind,
    pub speed: UsageSpeed,
    pub prompt_band: u8,
    pub reported_mode: u8,
    pub model_idx: u32,
    pub rate_model_idx: u32,
    pub project_idx: u32,
    pub records: u64,
    pub totals: UsageTokenTotals,
    pub cache_creation_1h_tokens: u64,
    pub reported_cost_usd: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionTag {
    pub time_key: i64,
    pub provider: UsageProviderKind,
    pub project_idx: u32,
    pub session_hash: u64,
}

#[derive(Debug, Clone, Default)]
pub struct UsageRollup {
    pub models: Vec<String>,
    pub projects: Vec<String>,
    pub days: Vec<String>,
    pub daily_cells: Vec<RollupCell>,
    pub daily_sessions: Vec<SessionTag>,
    pub recent_since_ms: i64,
    pub recent_cells: Vec<RollupCell>,
    pub recent_sessions: Vec<SessionTag>,
    pub earliest_record_ms: Option<i64>,
    pub providers_with_data: BTreeSet<UsageProviderKind>,
    pub total_records: u64,
}

pub struct RollupBuilder {
    models: StringPool,
    projects: StringPool,
    day_cache: LocalDayCache,
    daily_idx: FxHashMap<RollupCellKey, usize>,
    daily_cells: Vec<RollupCell>,
    daily_sessions: FxHashSet<SessionTag>,
    recent_since_ms: i64,
    recent_idx: FxHashMap<RollupCellKey, usize>,
    recent_cells: Vec<RollupCell>,
    recent_sessions: FxHashSet<SessionTag>,
    earliest_record_ms: Option<i64>,
    providers_with_data: BTreeSet<UsageProviderKind>,
    total_records: u64,
}

impl RollupBuilder {
    pub fn new(now_ms: i64) -> Self {
        Self {
            models: StringPool::default(),
            projects: StringPool::default(),
            day_cache: LocalDayCache::default(),
            daily_idx: FxHashMap::default(),
            daily_cells: Vec::new(),
            daily_sessions: FxHashSet::default(),
            recent_since_ms: now_ms.saturating_sub(48 * HOUR_MS),
            recent_idx: FxHashMap::default(),
            recent_cells: Vec::new(),
            recent_sessions: FxHashSet::default(),
            earliest_record_ms: None,
            providers_with_data: BTreeSet::new(),
            total_records: 0,
        }
    }

    pub fn push_record(&mut self, rec: &UsageRecord) {
        self.earliest_record_ms = Some(
            self.earliest_record_ms
                .map_or(rec.timestamp_ms, |m| m.min(rec.timestamp_ms)),
        );
        self.providers_with_data.insert(rec.provider);
        self.total_records += 1;

        let model_idx = self.models.intern(&rec.model);
        let rate_model_idx = rec
            .rate_model
            .as_deref()
            .map(|rm| self.models.intern(rm))
            .unwrap_or(NONE_IDX);
        let project_idx = rec
            .project
            .as_deref()
            .map(fast_trim)
            .filter(|s| !s.is_empty())
            .map(|p| self.projects.intern(p))
            .unwrap_or(NONE_IDX);

        let day_idx = i64::from(self.day_cache.day_idx_for_ms(rec.timestamp_ms));
        let prompt_band = prompt_tier_band(rec.totals.prompt_tokens());
        let valid_cost = valid_reported_cost(rec.reported_cost_usd);
        let reported_mode = match valid_cost {
            None => 0u8,
            Some(_) if rec.totals.total_tokens() > 0 => 1u8,
            Some(_) => 2u8,
        };
        let rep_cost = valid_cost.unwrap_or(0.0);
        let cc_1h = rec
            .cache_creation_1h_tokens
            .min(rec.totals.cache_creation_tokens);

        let dkey = RollupCellKey {
            time_key: day_idx,
            provider: rec.provider,
            speed: rec.speed,
            prompt_band,
            reported_mode,
            model_idx,
            rate_model_idx,
            project_idx,
        };
        if let Some(&pos) = self.daily_idx.get(&dkey) {
            let cell = &mut self.daily_cells[pos];
            cell.records += 1;
            cell.totals.add_assign(rec.totals);
            cell.cache_creation_1h_tokens = cell.cache_creation_1h_tokens.saturating_add(cc_1h);
            saturating_add_f64(&mut cell.reported_cost_usd, rep_cost);
        } else {
            let pos = self.daily_cells.len();
            self.daily_idx.insert(dkey, pos);
            self.daily_cells.push(RollupCell {
                time_key: day_idx,
                provider: rec.provider,
                speed: rec.speed,
                prompt_band,
                reported_mode,
                model_idx,
                rate_model_idx,
                project_idx,
                records: 1,
                totals: rec.totals,
                cache_creation_1h_tokens: cc_1h,
                reported_cost_usd: rep_cost,
            });
        }

        let sess_hash = (!rec.session_id.is_empty()).then(|| hash_session_id(&rec.session_id));
        if let Some(sh) = sess_hash {
            self.daily_sessions.insert(SessionTag {
                time_key: day_idx,
                provider: rec.provider,
                project_idx,
                session_hash: sh,
            });
        }

        if rec.timestamp_ms >= self.recent_since_ms {
            let minute_ms = rec.timestamp_ms.div_euclid(60_000) * 60_000;
            let rkey = RollupCellKey {
                time_key: minute_ms,
                ..dkey
            };
            if let Some(&pos) = self.recent_idx.get(&rkey) {
                let cell = &mut self.recent_cells[pos];
                cell.records += 1;
                cell.totals.add_assign(rec.totals);
                cell.cache_creation_1h_tokens = cell.cache_creation_1h_tokens.saturating_add(cc_1h);
                saturating_add_f64(&mut cell.reported_cost_usd, rep_cost);
            } else {
                let pos = self.recent_cells.len();
                self.recent_idx.insert(rkey, pos);
                self.recent_cells.push(RollupCell {
                    time_key: minute_ms,
                    provider: rec.provider,
                    speed: rec.speed,
                    prompt_band,
                    reported_mode,
                    model_idx,
                    rate_model_idx,
                    project_idx,
                    records: 1,
                    totals: rec.totals,
                    cache_creation_1h_tokens: cc_1h,
                    reported_cost_usd: rep_cost,
                });
            }
            if let Some(sh) = sess_hash {
                self.recent_sessions.insert(SessionTag {
                    time_key: minute_ms,
                    provider: rec.provider,
                    project_idx,
                    session_hash: sh,
                });
            }
        }
    }

    pub fn finish(mut self) -> UsageRollup {
        let mut models = self.models.values;
        models.shrink_to_fit();
        let mut projects = self.projects.values;
        projects.shrink_to_fit();
        let mut days = self.day_cache.into_days();
        days.shrink_to_fit();
        self.daily_cells.shrink_to_fit();
        let mut daily_sessions: Vec<SessionTag> = self.daily_sessions.into_iter().collect();
        daily_sessions.shrink_to_fit();
        self.recent_cells.shrink_to_fit();
        let mut recent_sessions: Vec<SessionTag> = self.recent_sessions.into_iter().collect();
        recent_sessions.shrink_to_fit();
        UsageRollup {
            models,
            projects,
            days,
            daily_cells: self.daily_cells,
            daily_sessions,
            recent_since_ms: self.recent_since_ms,
            recent_cells: self.recent_cells,
            recent_sessions,
            earliest_record_ms: self.earliest_record_ms,
            providers_with_data: self.providers_with_data,
            total_records: self.total_records,
        }
    }
}

pub fn aggregate_rollup(
    rollup: &UsageRollup,
    window: &UsageWindow,
    rates: &RateTable,
    overrides: Option<&RateTable>,
    aliases: &HashMap<String, String>,
    project_resolver: &mut ProjectRootResolver,
) -> Vec<UsageBucket> {
    if rollup.total_records == 0 {
        return Vec::new();
    }

    let hourly_bounds = match (window.since_time_ms, window.until_time_ms) {
        (Some(s), Some(u)) if window.resolution == ChartResolution::Hour => Some((s, u)),
        _ => None,
    };

    let mut proj_pool = StringPool::default();
    let mut resolved_projects: Vec<u32> = Vec::with_capacity(rollup.projects.len());
    for raw_p in &rollup.projects {
        let resolved = project_resolver.resolve(raw_p);
        let id = if resolved.is_empty() {
            NONE_IDX
        } else {
            proj_pool.intern(&resolved)
        };
        resolved_projects.push(id);
    }

    let mut model_pool = StringPool::default();
    let mut base_model_ids: Vec<u32> = Vec::with_capacity(rollup.models.len());
    for m in &rollup.models {
        base_model_ids.push(model_pool.intern(m));
    }

    let mut alias_targets: FxHashMap<String, (u32, u32, u32)> = FxHashMap::default();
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
        alias_targets.insert(src.trim().to_ascii_lowercase(), (dst_idx, ag_rm, pi_rm));
    }
    let model_alias_hit: Vec<Option<(u32, u32, u32)>> = if alias_targets.is_empty() {
        vec![None; rollup.models.len()]
    } else {
        rollup
            .models
            .iter()
            .map(|m| {
                let key = fast_trim(m).to_ascii_lowercase();
                alias_targets.get(&key).copied()
            })
            .collect()
    };

    let mut rate_memo: FxHashMap<RateCacheKey, (Option<&ModelRate>, bool)> = FxHashMap::default();
    let mut buckets: FxHashMap<BucketKey, MutableBucket> = FxHashMap::default();
    let mut scope_to_bucket: FxHashMap<(u32, Option<i64>, UsageProviderKind, u32), BucketKey> =
        FxHashMap::default();
    let mut session_hashes: Vec<u64> = Vec::new();
    let mut session_hash_to_idx: FxHashMap<u64, u32> = FxHashMap::default();

    let mut period_strings: Vec<String> = Vec::new();
    let mut period_to_idx: FxHashMap<String, u32> = FxHashMap::default();
    let mut intern_period = |p: String| -> u32 {
        if let Some(&idx) = period_to_idx.get(&p) {
            idx
        } else {
            let idx = period_strings.len() as u32;
            period_to_idx.insert(p.clone(), idx);
            period_strings.push(p);
            idx
        }
    };

    if let Some((since_ms, until_ms)) = hourly_bounds {
        let mut day_cache = LocalDayCache::default();
        let mut hour_to_period: FxHashMap<i64, u32> = FxHashMap::default();
        for cell in &rollup.recent_cells {
            if cell.time_key < since_ms || cell.time_key >= until_ms {
                continue;
            }
            let hour_idx = (cell.time_key - since_ms).div_euclid(HOUR_MS);
            let h_start = since_ms + hour_idx * HOUR_MS;
            let period_idx = *hour_to_period.entry(h_start).or_insert_with(|| {
                let d_idx = day_cache.day_idx_for_ms(h_start);
                intern_period(day_cache.day_str(d_idx).to_string())
            });
            let project_idx = if cell.project_idx == NONE_IDX {
                NONE_IDX
            } else {
                resolved_projects[cell.project_idx as usize]
            };
            let (model_idx, rate_model_idx, raw_model_idx) =
                if let Some((dst_idx, ag_rm, pi_rm)) = model_alias_hit[cell.model_idx as usize] {
                    let rm_idx = match cell.provider {
                        UsageProviderKind::Antigravity => ag_rm,
                        UsageProviderKind::Pi => pi_rm,
                        _ => NONE_IDX,
                    };
                    (dst_idx, rm_idx, base_model_ids[cell.model_idx as usize])
                } else {
                    let rm_idx = if cell.rate_model_idx == NONE_IDX {
                        NONE_IDX
                    } else {
                        base_model_ids[cell.rate_model_idx as usize]
                    };
                    (base_model_ids[cell.model_idx as usize], rm_idx, NONE_IDX)
                };
            let bkey = BucketKey {
                period_idx,
                hour_start_ms: Some(h_start),
                provider: cell.provider,
                model_idx,
                project_idx,
            };
            scope_to_bucket
                .entry((period_idx, Some(h_start), cell.provider, project_idx))
                .or_insert(bkey);
            accumulate_rollup_cell(
                &mut buckets,
                bkey,
                *cell,
                model_idx,
                rate_model_idx,
                raw_model_idx,
                &model_pool,
                rates,
                overrides,
                &mut rate_memo,
            );
        }
        for tag in &rollup.recent_sessions {
            if tag.time_key < since_ms || tag.time_key >= until_ms {
                continue;
            }
            let hour_idx = (tag.time_key - since_ms).div_euclid(HOUR_MS);
            let h_start = since_ms + hour_idx * HOUR_MS;
            let Some(&period_idx) = hour_to_period.get(&h_start) else {
                continue;
            };
            let project_idx = if tag.project_idx == NONE_IDX {
                NONE_IDX
            } else {
                resolved_projects[tag.project_idx as usize]
            };
            if let Some(&bkey) =
                scope_to_bucket.get(&(period_idx, Some(h_start), tag.provider, project_idx))
                && let Some(bucket) = buckets.get_mut(&bkey)
            {
                let sidx = *session_hash_to_idx
                    .entry(tag.session_hash)
                    .or_insert_with(|| {
                        let id = session_hashes.len() as u32;
                        session_hashes.push(tag.session_hash);
                        id
                    });
                bucket.sessions.insert(sidx);
            }
        }
    } else {
        let since_day = window.since_day.as_str();
        let until_day = window.until_day.as_str();
        let resolution = window.resolution;
        let mut day_period: Vec<Option<u32>> = Vec::with_capacity(rollup.days.len());
        for day in &rollup.days {
            if day.as_str() < since_day || day.as_str() > until_day {
                day_period.push(None);
                continue;
            }
            let period_str = match resolution {
                ChartResolution::Hour | ChartResolution::Day => day.clone(),
                ChartResolution::Week => super::format::week_start_day(day),
                ChartResolution::Month => super::format::month_key(day).to_string(),
            };
            day_period.push(Some(intern_period(period_str)));
        }

        for cell in &rollup.daily_cells {
            let Some(period_idx) = day_period.get(cell.time_key as usize).copied().flatten() else {
                continue;
            };
            let project_idx = if cell.project_idx == NONE_IDX {
                NONE_IDX
            } else {
                resolved_projects[cell.project_idx as usize]
            };
            let (model_idx, rate_model_idx, raw_model_idx) =
                if let Some((dst_idx, ag_rm, pi_rm)) = model_alias_hit[cell.model_idx as usize] {
                    let rm_idx = match cell.provider {
                        UsageProviderKind::Antigravity => ag_rm,
                        UsageProviderKind::Pi => pi_rm,
                        _ => NONE_IDX,
                    };
                    (dst_idx, rm_idx, base_model_ids[cell.model_idx as usize])
                } else {
                    let rm_idx = if cell.rate_model_idx == NONE_IDX {
                        NONE_IDX
                    } else {
                        base_model_ids[cell.rate_model_idx as usize]
                    };
                    (base_model_ids[cell.model_idx as usize], rm_idx, NONE_IDX)
                };
            let bkey = BucketKey {
                period_idx,
                hour_start_ms: None,
                provider: cell.provider,
                model_idx,
                project_idx,
            };
            scope_to_bucket
                .entry((period_idx, None, cell.provider, project_idx))
                .or_insert(bkey);
            accumulate_rollup_cell(
                &mut buckets,
                bkey,
                *cell,
                model_idx,
                rate_model_idx,
                raw_model_idx,
                &model_pool,
                rates,
                overrides,
                &mut rate_memo,
            );
        }

        for tag in &rollup.daily_sessions {
            let Some(period_idx) = day_period.get(tag.time_key as usize).copied().flatten() else {
                continue;
            };
            let project_idx = if tag.project_idx == NONE_IDX {
                NONE_IDX
            } else {
                resolved_projects[tag.project_idx as usize]
            };
            if let Some(&bkey) = scope_to_bucket.get(&(period_idx, None, tag.provider, project_idx))
                && let Some(bucket) = buckets.get_mut(&bkey)
            {
                let sidx = *session_hash_to_idx
                    .entry(tag.session_hash)
                    .or_insert_with(|| {
                        let id = session_hashes.len() as u32;
                        session_hashes.push(tag.session_hash);
                        id
                    });
                bucket.sessions.insert(sidx);
            }
        }
    }

    let hash_strings: Vec<String> = session_hashes
        .into_iter()
        .map(|h| format!("{h:016x}"))
        .collect();
    buckets
        .into_iter()
        .map(|(k, b)| {
            let sessions = match &b.sessions {
                SmallSessionIds::Inline { ids, len } => ids[..*len as usize]
                    .iter()
                    .map(|&id| hash_strings[id as usize].clone())
                    .collect(),
                SmallSessionIds::Set(set) => set
                    .iter()
                    .map(|&id| hash_strings[id as usize].clone())
                    .collect(),
            };
            UsageBucket {
                day: period_strings[k.period_idx as usize].clone(),
                hour_start_ms: k.hour_start_ms,
                provider: k.provider,
                model: model_pool.get(k.model_idx).to_string(),
                project: (k.project_idx != NONE_IDX)
                    .then(|| proj_pool.get(k.project_idx).to_string()),
                totals: b.totals,
                cost_usd: b.cost_usd,
                cache_savings_usd: b.cache_savings_usd,
                category_cost: b.category_cost,
                speed_cost: b.speed_cost,
                records: b.records,
                unpriced_records: b.unpriced_records,
                unpriced_tokens: b.unpriced_tokens,
                provider_reported_records: b.provider_reported_records,
                sessions,
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn accumulate_rollup_cell<'a>(
    buckets: &mut FxHashMap<BucketKey, MutableBucket>,
    bkey: BucketKey,
    cell: RollupCell,
    model_idx: u32,
    rate_model_idx: u32,
    raw_model_idx: u32,
    model_pool: &StringPool,
    rates: &'a RateTable,
    overrides: Option<&'a RateTable>,
    rate_memo: &mut FxHashMap<RateCacheKey, (Option<&'a ModelRate>, bool)>,
) {
    let rkey = RateCacheKey {
        model_idx,
        rate_model_idx,
        raw_model_idx,
    };
    let (rate, is_override) = *rate_memo.entry(rkey).or_insert_with(|| {
        let model = model_pool.get(model_idx);
        let rate_model = (rate_model_idx != NONE_IDX).then(|| model_pool.get(rate_model_idx));
        let raw_model = (raw_model_idx != NONE_IDX).then(|| model_pool.get(raw_model_idx));
        resolve_effective_rate(rates, model, rate_model, raw_model, overrides)
    });

    let reported = (cell.reported_mode != 0).then_some(cell.reported_cost_usd);
    let (priced, savings) = price_and_savings_with_prompt_and_rate(
        rate,
        is_override,
        cell.totals,
        prompt_band_representative(cell.prompt_band),
        cell.cache_creation_1h_tokens,
        reported,
        cell.speed,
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
        sessions: SmallSessionIds::default(),
    });

    bucket.totals.add_assign(cell.totals);
    saturating_add_f64(&mut bucket.cost_usd, priced.cost_usd);
    saturating_add_f64(&mut bucket.cache_savings_usd, savings);
    match priced.category_cost_usd {
        Some(cat) => bucket.category_cost.add_assign(cat),
        None => saturating_add_f64(&mut bucket.category_cost.unsplit, priced.cost_usd),
    }
    match cell.speed {
        UsageSpeed::Standard => {
            saturating_add_f64(&mut bucket.speed_cost.standard, priced.cost_usd)
        }
        UsageSpeed::Fast => saturating_add_f64(&mut bucket.speed_cost.fast, priced.cost_usd),
        UsageSpeed::Ultrafast => {
            saturating_add_f64(&mut bucket.speed_cost.ultrafast, priced.cost_usd)
        }
    }
    saturating_add_f64(&mut bucket.speed_cost.premium, priced.speed_premium_usd);

    bucket.records = bucket.records.saturating_add(cell.records);
    match priced.cost_source {
        CostSource::Unpriced => {
            bucket.unpriced_records = bucket.unpriced_records.saturating_add(cell.records);
            bucket.unpriced_tokens = bucket
                .unpriced_tokens
                .saturating_add(cell.totals.total_tokens());
        }
        CostSource::ProviderReported => {
            bucket.provider_reported_records = bucket
                .provider_reported_records
                .saturating_add(cell.records);
        }
        CostSource::ModelPriced => {}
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
            project: project.map(Into::into),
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
            UsageRecord {
                provider: UsageProviderKind::Claude,
                timestamp_ms: now_ms - 5_000,
                model: "custom-src".into(),
                rate_model: None,
                session_id: "".into(),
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

        assert_eq!(merged.records, 2);
        assert_eq!(merged.sessions, 2);
        assert_eq!(merged.projects.len(), 1);
        assert_eq!(merged.projects[0].display_name, "app");
        assert_eq!(merged.projects[0].sessions, 2);
        let claude_cost = merged
            .provider_totals(UsageProviderKind::Claude)
            .unwrap()
            .cost_usd;
        let codex_cost = merged
            .provider_totals(UsageProviderKind::Codex)
            .unwrap()
            .cost_usd;
        assert!((claude_cost - 100.0).abs() < 1e-9);
        assert!((codex_cost - 10.0).abs() < 1e-9);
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
        use crate::usage::project::native_path;
        assert_eq!(merged.projects[0].project_key, native_path("/a/shared/app"));
        assert_eq!(merged.projects[1].project_key, native_path("/b/shared/app"));

        assert_eq!(crate::usage::format::normalize_project_path("."), None);
        assert_eq!(crate::usage::format::normalize_project_path("./"), None);
        let dot_rec = mk(UsageProviderKind::Claude, ".");
        let dot_buckets = aggregate_records(
            &[dot_rec],
            &window,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        assert_eq!(dot_buckets.len(), 1);
        assert_eq!(dot_buckets[0].project, None);
        let unassigned_filter: BTreeSet<String> = [UNASSIGNED_PROJECT_KEY.to_string()].into();
        let filtered = merge_buckets(&dot_buckets, &BTreeSet::new(), |b| {
            unassigned_filter.contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY))
        });
        assert_eq!(filtered.total_tokens, 1_000);
    }

    #[test]
    fn opencode_dedupe_selects_atomic_snapshot_and_aliases_match_case_insensitively() {
        let now_ms = chrono::Utc
            .with_ymd_and_hms(2026, 11, 20, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let window = make_window(WindowPreset::Days7, now_ms, None, None, None);
        let rates = RateTable::built_in_fallback();

        let oc_v1 = UsageRecord {
            provider: UsageProviderKind::OpenCode,
            timestamp_ms: now_ms - 5_000,
            model: "Claude-Opus-4-6".into(),
            rate_model: None,
            session_id: "oc-s1".into(),
            project: Some("/Users/dev/oc".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 100,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: Some("opencode:msg-reclass".into()),
        };
        let oc_v2 = UsageRecord {
            timestamp_ms: now_ms - 2_000,
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 0,
                cached_input_tokens: 100,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            ..oc_v1.clone()
        };

        let mut aliases_raw = BTreeMap::new();
        aliases_raw.insert("Claude-Opus-4-6".into(), "claude-sonnet-4-6".into());
        aliases_raw.insert("Foo".into(), "bar".into());
        aliases_raw.insert("Bar".into(), "foo".into());
        let aliases = resolve_model_aliases(&aliases_raw);
        assert_eq!(
            aliases.get("claude-opus-4-6").map(String::as_str),
            Some("claude-sonnet-4-6")
        );
        assert!(!aliases.contains_key("foo"));
        assert!(!aliases.contains_key("bar"));

        let mut resolver = ProjectRootResolver::pure();
        let buckets = aggregate_records(
            &[oc_v1, oc_v2],
            &window,
            &rates,
            None,
            &aliases,
            &mut resolver,
        );
        let merged = merge_buckets(&buckets, &BTreeSet::new(), |_| true);
        assert_eq!(merged.records, 1);
        assert_eq!(merged.total_tokens, 100);
        assert_eq!(merged.totals.uncached_input_tokens, 0);
        assert_eq!(merged.totals.cached_input_tokens, 100);
        assert_eq!(merged.projects.len(), 1);
        assert_eq!(merged.projects[0].display_name, "oc");
        assert_eq!(merged.models[0].model, "claude-sonnet-4-6");
    }

    #[test]
    fn opencode_dedupe_updates_model_day_claude_speed_upgrades_and_midnight_boundary_consistent() {
        let day1_late = chrono::Local
            .with_ymd_and_hms(2026, 11, 19, 23, 59, 59)
            .earliest()
            .unwrap()
            .timestamp_millis();
        let day2_early = chrono::Local
            .with_ymd_and_hms(2026, 11, 20, 0, 0, 2)
            .earliest()
            .unwrap()
            .timestamp_millis();
        let day2_noon = chrono::Local
            .with_ymd_and_hms(2026, 11, 20, 12, 0, 0)
            .earliest()
            .unwrap()
            .timestamp_millis();
        let rates = RateTable::built_in_fallback();
        let mut resolver = ProjectRootResolver::pure();

        let oc_old = UsageRecord {
            provider: UsageProviderKind::OpenCode,
            timestamp_ms: day1_late,
            model: "claude-haiku-4-5".into(),
            rate_model: None,
            session_id: "oc-s".into(),
            project: Some("/Users/dev/a".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 100,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 10,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: Some("opencode:msg-move".into()),
        };
        let oc_new = UsageRecord {
            timestamp_ms: day2_early,
            model: "claude-opus-4-6".into(),
            totals: UsageTokenTotals {
                uncached_input_tokens: 500,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 50,
                reasoning_tokens: 0,
            },
            ..oc_old.clone()
        };

        let claude_c1 = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: day1_late,
            model: "claude-opus-4-6".into(),
            rate_model: None,
            session_id: "cl-s".into(),
            project: Some("/Users/dev/a".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: Some("claude:turn-midnight".into()),
        };
        let claude_c2 = UsageRecord {
            timestamp_ms: day2_early,
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 300,
                reasoning_tokens: 0,
            },
            speed: UsageSpeed::Fast,
            ..claude_c1.clone()
        };

        let records = vec![oc_old, oc_new, claude_c1, claude_c2];
        let win_7d = make_window(WindowPreset::Days7, day2_noon, None, None, None);
        let win_today = make_window(
            WindowPreset::Custom,
            day2_noon,
            None,
            Some("2026-11-20"),
            Some("2026-11-20"),
        );
        let win_yest = make_window(
            WindowPreset::Custom,
            day2_noon,
            None,
            Some("2026-11-19"),
            Some("2026-11-19"),
        );

        let b_7d = aggregate_records(
            &records,
            &win_7d,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let b_today = aggregate_records(
            &records,
            &win_today,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let b_yest = aggregate_records(
            &records,
            &win_yest,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );

        let m_7d = merge_buckets(&b_7d, &BTreeSet::new(), |_| true);
        let m_today = merge_buckets(&b_today, &BTreeSet::new(), |_| true);
        let m_yest = merge_buckets(&b_yest, &BTreeSet::new(), |_| true);

        assert_eq!(m_yest.records, 0);
        assert_eq!(m_today.records, 2);
        assert_eq!(m_7d.records, 2);
        assert_eq!(m_today.total_tokens, m_7d.total_tokens);
        assert!((m_today.cost_usd - m_7d.cost_usd).abs() < 1e-6);
        assert_eq!(m_7d.models.len(), 2);
        assert!(m_7d.models.iter().all(|m| m.model == "claude-opus-4-6"));
        assert!(m_7d.speed_cost.fast > 0.0);
        assert!(m_7d.speed_cost.standard > 0.0);
        assert_eq!(m_7d.daily.iter().filter(|d| d.total_tokens > 0).count(), 1);
    }

    #[test]
    fn opencode_duplicate_cost_order_independent_and_overflow_safe() {
        let now_ms = chrono::Utc
            .with_ymd_and_hms(2026, 11, 20, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let window = make_window(WindowPreset::Days7, now_ms, None, None, None);
        let rates = RateTable::built_in_fallback();
        let mut resolver = ProjectRootResolver::pure();

        let older_cost = UsageRecord {
            provider: UsageProviderKind::OpenCode,
            timestamp_ms: now_ms - 5_000,
            model: "claude-sonnet-4-6".into(),
            rate_model: None,
            session_id: "oc-ord".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(0.123),
            speed: UsageSpeed::Standard,
            dedupe_key: Some("opencode:msg-order".into()),
        };
        let newer_no_cost = UsageRecord {
            timestamp_ms: now_ms - 1_000,
            reported_cost_usd: None,
            ..older_cost.clone()
        };

        let b_ab = aggregate_records(
            &[older_cost.clone(), newer_no_cost.clone()],
            &window,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let b_ba = aggregate_records(
            &[newer_no_cost.clone(), older_cost],
            &window,
            &rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let m_ab = merge_buckets(&b_ab, &BTreeSet::new(), |_| true);
        let m_ba = merge_buckets(&b_ba, &BTreeSet::new(), |_| true);
        assert!((m_ab.cost_usd - 0.123).abs() < 1e-9);
        assert!((m_ba.cost_usd - 0.123).abs() < 1e-9);
        assert_eq!(m_ab.cost_quality.provider_reported_records, 1);
        assert_eq!(m_ba.cost_quality.provider_reported_records, 1);

        let tie_low = UsageRecord {
            timestamp_ms: now_ms - 5_000,
            reported_cost_usd: Some(0.10),
            dedupe_key: Some("opencode:msg-cost-tie".into()),
            ..newer_no_cost.clone()
        };
        let tie_high = UsageRecord {
            reported_cost_usd: Some(0.25),
            ..tie_low.clone()
        };
        let m_tie_ab = merge_buckets(
            &aggregate_records(
                &[tie_low.clone(), tie_high.clone()],
                &window,
                &rates,
                None,
                &HashMap::new(),
                &mut resolver,
            ),
            &BTreeSet::new(),
            |_| true,
        );
        let m_tie_ba = merge_buckets(
            &aggregate_records(
                &[tie_high, tie_low],
                &window,
                &rates,
                None,
                &HashMap::new(),
                &mut resolver,
            ),
            &BTreeSet::new(),
            |_| true,
        );
        assert!((m_tie_ab.cost_usd - 0.25).abs() < 1e-9);
        assert!((m_tie_ba.cost_usd - 0.25).abs() < 1e-9);

        let huge_rates = RateTable::parse_litellm_json(&serde_json::json!({
            "custom/ovf-model": {
                "input_cost_per_token": 1e304,
                "output_cost_per_token": 1e304
            }
        }));
        let huge_rec = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: now_ms - 2_000,
            model: "ovf-model".into(),
            rate_model: None,
            session_id: "s-ovf".into(),
            project: Some("/tmp/ovf-proj".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 10_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };
        let b_huge = aggregate_records(
            &[huge_rec.clone(), huge_rec],
            &window,
            &huge_rates,
            None,
            &HashMap::new(),
            &mut resolver,
        );
        let m_huge = merge_buckets(&b_huge, &BTreeSet::new(), |_| true);
        assert!(m_huge.cost_usd.is_finite() && m_huge.cost_usd == f64::MAX);
        assert!(m_huge.providers[0].cost_usd.is_finite());
        assert!(m_huge.models[0].cost_usd.is_finite());
        assert!(m_huge.projects[0].cost_usd.is_finite());
        assert!(m_huge.daily.iter().all(|d| d.cost_usd.is_finite()));

        let bucket_ovf = UsageBucket {
            provider: UsageProviderKind::Claude,
            day: "2026-11-20".into(),
            hour_start_ms: Some(now_ms - 3_600_000),
            model: "ovf-model".into(),
            project: Some("ovf-proj".into()),
            totals: UsageTokenTotals::default(),
            cost_usd: 1e308,
            cache_savings_usd: 1e308,
            category_cost: CategoryCost {
                input: 1e308,
                ..CategoryCost::default()
            },
            speed_cost: SpeedCost {
                standard: 1e308,
                ..SpeedCost::default()
            },
            records: 1,
            unpriced_records: 0,
            unpriced_tokens: 0,
            provider_reported_records: 0,
            sessions: vec!["s1".into()],
        };
        let m_pair = merge_buckets(&[bucket_ovf.clone(), bucket_ovf], &BTreeSet::new(), |_| {
            true
        });
        assert!(m_pair.cost_usd.is_finite() && m_pair.cost_usd == f64::MAX);
        assert!(m_pair.cost_quality.cache_savings_usd.is_finite());
        assert!(m_pair.category_cost.input.is_finite());
        assert!(m_pair.speed_cost.standard.is_finite());
        assert!(m_pair.providers[0].cost_usd.is_finite());
        assert!(m_pair.models[0].cost_usd.is_finite());
        assert!(m_pair.projects[0].cost_usd.is_finite());
        assert!(m_pair.daily[0].cost_usd.is_finite());
        assert!(m_pair.hourly[0].cost_usd.is_finite());
        assert_eq!(crate::usage::format::format_usd(f64::INFINITY), "$∞");
    }

    #[test]
    fn opencode_duplicates_more_than_48h_apart_respect_final_day() {
        let day1_ms = chrono::Utc
            .with_ymd_and_hms(2026, 11, 15, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let day4_ms = chrono::Utc
            .with_ymd_and_hms(2026, 11, 18, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let now_ms = chrono::Utc
            .with_ymd_and_hms(2026, 11, 20, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let rates = RateTable::built_in_fallback();
        let mut resolver = ProjectRootResolver::pure();

        let rec_day1 = UsageRecord {
            provider: UsageProviderKind::OpenCode,
            timestamp_ms: day1_ms,
            model: "claude-sonnet-4-6".into(),
            rate_model: None,
            session_id: "oc-far".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: Some("opencode:msg-far-apart".into()),
        };
        let rec_day4 = UsageRecord {
            timestamp_ms: day4_ms,
            totals: UsageTokenTotals {
                uncached_input_tokens: 4_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 400,
                reasoning_tokens: 0,
            },
            ..rec_day1.clone()
        };
        let recs = [rec_day1, rec_day4];

        let day1_str = crate::usage::format::local_day_string(day1_ms);
        let day4_str = crate::usage::format::local_day_string(day4_ms);
        let win_day1 = make_window(
            WindowPreset::Custom,
            now_ms,
            None,
            Some(&day1_str),
            Some(&day1_str),
        );
        let win_day4 = make_window(
            WindowPreset::Custom,
            now_ms,
            None,
            Some(&day4_str),
            Some(&day4_str),
        );
        let win_7d = make_window(WindowPreset::Days7, now_ms, None, None, None);

        let m_day1 = merge_buckets(
            &aggregate_records(
                &recs,
                &win_day1,
                &rates,
                None,
                &HashMap::new(),
                &mut resolver,
            ),
            &BTreeSet::new(),
            |_| true,
        );
        let m_day4 = merge_buckets(
            &aggregate_records(
                &recs,
                &win_day4,
                &rates,
                None,
                &HashMap::new(),
                &mut resolver,
            ),
            &BTreeSet::new(),
            |_| true,
        );
        let m_7d = merge_buckets(
            &aggregate_records(&recs, &win_7d, &rates, None, &HashMap::new(), &mut resolver),
            &BTreeSet::new(),
            |_| true,
        );

        assert_eq!(m_day1.records, 0);
        assert_eq!(m_day1.total_tokens, 0);
        assert_eq!(m_day4.records, 1);
        assert_eq!(m_day4.total_tokens, 4_400);
        assert_eq!(m_7d.records, 1);
        assert_eq!(m_7d.total_tokens, 4_400);

        let oc_shared_a = UsageRecord {
            provider: UsageProviderKind::OpenCode,
            timestamp_ms: day4_ms,
            model: "claude-sonnet-4-6".into(),
            rate_model: None,
            session_id: "oc-uf".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: Some("opencode:id-a\x1fid-shared".into()),
        };
        let oc_shared_b = UsageRecord {
            project: Some("/Users/dev/merged".into()),
            dedupe_key: Some("opencode:id-b\x1fid-shared".into()),
            ..oc_shared_a.clone()
        };
        let oc_lasso_1 = UsageRecord {
            dedupe_key: Some("opencode:l-a\x1fl-b\x1fl-d".into()),
            ..oc_shared_a.clone()
        };
        let oc_lasso_2 = UsageRecord {
            dedupe_key: Some("opencode:l-b\x1fl-a".into()),
            ..oc_shared_a.clone()
        };
        let oc_lasso_3 = UsageRecord {
            dedupe_key: Some("opencode:l-d".into()),
            ..oc_shared_a.clone()
        };
        let uf_merged = merge_buckets(
            &aggregate_records(
                &[oc_shared_a, oc_shared_b, oc_lasso_1, oc_lasso_2, oc_lasso_3],
                &win_7d,
                &rates,
                None,
                &HashMap::new(),
                &mut resolver,
            ),
            &BTreeSet::new(),
            |_| true,
        );
        assert_eq!(uf_merged.records, 2);
        assert_eq!(uf_merged.total_tokens, 2_200);
    }
}
