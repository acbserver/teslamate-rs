use chrono::{DateTime, Datelike, Duration, FixedOffset, Timelike, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};

use crate::error::{DbError, Result};
use crate::types::BillingType;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TariffRule {
    pub id: i32,
    pub geofence_id: i32,
    pub label: String,
    pub start_minute: i16,
    pub end_minute: i16,
    pub cost_per_kwh: f64,
    pub days_mask: i16,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TariffRuleInput {
    pub label: String,
    pub start_minute: i16,
    pub end_minute: i16,
    pub cost_per_kwh: f64,
    #[serde(default = "default_days_mask")]
    pub days_mask: i16,
}

fn default_days_mask() -> i16 {
    127
}

/// Lazily ensures `public.tm_manual_charge_costs` exists without touching `public.schema_migrations`
/// or acquiring DDL locks once created.
pub async fn ensure_manual_charge_costs_table(pool: &PgPool) -> Result<()> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.tm_manual_charge_costs') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if exists {
        return Ok(());
    }
    let mut conn = pool.acquire().await?;
    let _ = sqlx::query("SET client_min_messages = WARNING")
        .execute(&mut *conn)
        .await;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS public.tm_manual_charge_costs (
            charging_process_id INTEGER PRIMARY KEY REFERENCES public.charging_processes(id) ON DELETE CASCADE,
            updated_at TIMESTAMP NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC')
        )",
    )
    .execute(&mut *conn)
    .await?;
    let _ = sqlx::query("SET client_min_messages = NOTICE")
        .execute(&mut *conn)
        .await;
    Ok(())
}

/// Ensures the optional Time-of-Use tariff table exists alongside official Ecto tables.
pub async fn ensure_tou_tariff_schema(pool: &PgPool) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let _ = sqlx::query("SET client_min_messages = WARNING")
        .execute(&mut *conn)
        .await;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS public.tm_geofence_tariffs (
            id SERIAL PRIMARY KEY,
            geofence_id INTEGER NOT NULL REFERENCES public.geofences(id) ON DELETE CASCADE,
            label TEXT NOT NULL DEFAULT '',
            start_minute SMALLINT NOT NULL CHECK (start_minute >= 0 AND start_minute < 1440),
            end_minute SMALLINT NOT NULL CHECK (end_minute >= 0 AND end_minute < 1440),
            cost_per_kwh NUMERIC(8,4) NOT NULL,
            days_mask SMALLINT NOT NULL DEFAULT 127
        )",
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS tm_geofence_tariffs_geofence_id_idx
         ON public.tm_geofence_tariffs (geofence_id)",
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS public.tm_manual_charge_costs (
            charging_process_id INTEGER PRIMARY KEY REFERENCES public.charging_processes(id) ON DELETE CASCADE,
            updated_at TIMESTAMP NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC')
        )",
    )
    .execute(&mut *conn)
    .await?;

    let _ = sqlx::query("SET client_min_messages = NOTICE")
        .execute(&mut *conn)
        .await;
    Ok(())
}

pub fn try_fixed_tz_offset_secs(tz: &str) -> Option<i32> {
    try_parse_fixed_tz_offset(tz)
}

fn try_parse_fixed_tz_offset(tz: &str) -> Option<i32> {
    let t = tz.trim();
    if t.eq_ignore_ascii_case("UTC") || t.eq_ignore_ascii_case("Etc/UTC") {
        return Some(0);
    }
    if t == "Asia/Shanghai"
        || t == "Asia/Hong_Kong"
        || t == "Asia/Taipei"
        || t == "Asia/Singapore"
        || t == "PRC"
    {
        return Some(8 * 3600);
    }
    if t == "Asia/Tokyo" || t == "Asia/Seoul" {
        return Some(9 * 3600);
    }
    if let Some(sign) = t.strip_prefix('+') {
        if let Some((hh, mm)) = sign.split_once(':')
            && hh.len() <= 2
            && mm.len() == 2
            && hh.bytes().all(|b| b.is_ascii_digit())
            && mm.bytes().all(|b| b.is_ascii_digit())
            && let (Ok(h), Ok(m)) = (hh.parse::<i32>(), mm.parse::<i32>())
            && (0..=14).contains(&h)
            && (0..=59).contains(&m)
            && !(h == 14 && m > 0)
        {
            return Some(h * 3600 + m * 60);
        }
    } else if let Some(sign) = t.strip_prefix('-')
        && let Some((hh, mm)) = sign.split_once(':')
        && hh.len() <= 2
        && mm.len() == 2
        && hh.bytes().all(|b| b.is_ascii_digit())
        && mm.bytes().all(|b| b.is_ascii_digit())
        && let (Ok(h), Ok(m)) = (hh.parse::<i32>(), mm.parse::<i32>())
        && (0..=14).contains(&h)
        && (0..=59).contains(&m)
        && !(h == 14 && m > 0)
    {
        return Some(-(h * 3600 + m * 60));
    }
    None
}

/// Resolves a timezone string into a fixed UTC offset in seconds (defaults to host local offset).
pub fn parse_tz_offset_secs(tz: &str) -> i32 {
    try_parse_fixed_tz_offset(tz)
        .unwrap_or_else(|| chrono::Local::now().offset().local_minus_utc())
}

#[derive(Clone, Debug)]
enum ResolvedTz {
    Fixed(i32),
    Iana(String),
}

async fn resolve_tz(pool: &PgPool, tz: &str) -> Result<ResolvedTz> {
    if let Some(secs) = try_parse_fixed_tz_offset(tz) {
        return Ok(ResolvedTz::Fixed(secs));
    }
    let canonical: Option<String> = sqlx::query_scalar(
        "SELECT name FROM pg_timezone_names WHERE lower(name) = lower($1) LIMIT 1",
    )
    .bind(tz.trim())
    .fetch_optional(pool)
    .await?;
    canonical
        .map(ResolvedTz::Iana)
        .ok_or_else(|| DbError::Config(format!("unknown timezone: {}", tz.trim())))
}

type OffsetChange = (DateTime<Utc>, i32);
type OffsetWindow<'a> = (&'a [OffsetChange], DateTime<Utc>, DateTime<Utc>);
type OwnedOffsetWindow = (Vec<OffsetChange>, DateTime<Utc>, DateTime<Utc>);

fn collapse_offset_rows(rows: Vec<OffsetChange>, min_utc: DateTime<Utc>) -> Vec<OffsetChange> {
    let mut changes = Vec::new();
    for (ts, off) in rows {
        if changes.last().is_none_or(|&(_, prev_off)| prev_off != off) {
            changes.push((ts, off));
        }
    }
    if changes.is_empty() {
        changes.push((min_utc, 0));
    }
    changes
}

async fn load_offset_changes<'e, E>(
    exec: E,
    tz: &ResolvedTz,
    min_utc: DateTime<Utc>,
    max_utc: DateTime<Utc>,
) -> Result<Vec<(DateTime<Utc>, i32)>>
where
    E: sqlx::PgExecutor<'e>,
{
    match tz {
        ResolvedTz::Fixed(secs) => Ok(vec![(min_utc, *secs)]),
        ResolvedTz::Iana(name) => {
            // Clamp single-session window at 60 days so corrupt multi-year open intervals can't explode generate_series.
            let max_clamped = if (max_utc - min_utc) > Duration::days(60) {
                min_utc + Duration::days(60)
            } else {
                max_utc
            };
            let rows: Vec<(DateTime<Utc>, i32)> = sqlx::query_as(
                "SELECT gs,
                        round(EXTRACT(EPOCH FROM ((gs AT TIME ZONE $3) - (gs AT TIME ZONE 'UTC'))))::int4 AS off_secs
                 FROM generate_series(
                     date_trunc('hour', $1::timestamptz) - interval '1 hour',
                     date_trunc('hour', $2::timestamptz) + interval '2 hours',
                     interval '15 minutes'
                 ) AS gs
                 ORDER BY gs ASC",
            )
            .bind(min_utc)
            .bind(max_clamped)
            .bind(name)
            .fetch_all(exec)
            .await?;
            Ok(collapse_offset_rows(rows, min_utc))
        }
    }
}

/// Coarse-to-fine (6h -> 15m around transitions) DST offset table loader for multi-year batch TOU runs.
async fn load_offset_changes_batch(
    pool: &PgPool,
    tz: &ResolvedTz,
    min_utc: DateTime<Utc>,
    max_utc: DateTime<Utc>,
) -> Result<Option<OwnedOffsetWindow>> {
    let hi = max_utc.max(min_utc);
    if (hi - min_utc) > Duration::days(366 * 25) {
        return Ok(None);
    }
    match tz {
        ResolvedTz::Fixed(secs) => Ok(Some((vec![(min_utc, *secs)], min_utc, hi))),
        ResolvedTz::Iana(name) => {
            if (hi - min_utc) <= Duration::days(60) {
                let c = load_offset_changes(pool, tz, min_utc, hi).await?;
                return Ok(Some((c, min_utc, hi)));
            }
            let rows: Vec<(DateTime<Utc>, i32)> = sqlx::query_as(
                "WITH coarse AS (
                     SELECT gs AS t,
                            round(EXTRACT(EPOCH FROM ((gs AT TIME ZONE $3) - (gs AT TIME ZONE 'UTC'))))::int4 AS off_secs
                     FROM generate_series(
                         date_trunc('hour', $1::timestamptz) - interval '6 hours',
                         date_trunc('hour', $2::timestamptz) + interval '6 hours',
                         interval '6 hours'
                     ) AS gs
                 ),
                 pivots AS (
                     SELECT t FROM (
                         SELECT t, off_secs, lag(off_secs) OVER (ORDER BY t) AS prev_off
                         FROM coarse
                     ) s
                     WHERE prev_off IS NULL OR off_secs <> prev_off
                 )
                 SELECT DISTINCT ON (gs) gs,
                        round(EXTRACT(EPOCH FROM ((gs AT TIME ZONE $3) - (gs AT TIME ZONE 'UTC'))))::int4 AS off_secs
                 FROM pivots p
                 CROSS JOIN LATERAL generate_series(
                     p.t - interval '6 hours',
                     p.t + interval '15 minutes',
                     interval '15 minutes'
                 ) AS gs
                 ORDER BY gs ASC",
            )
            .bind(min_utc)
            .bind(hi)
            .bind(name)
            .fetch_all(pool)
            .await?;
            Ok(Some((collapse_offset_rows(rows, min_utc), min_utc, hi)))
        }
    }
}

fn offset_at(changes: &[(DateTime<Utc>, i32)], ts: DateTime<Utc>) -> i32 {
    let mut active = changes.first().map(|c| c.1).unwrap_or(0);
    for &(change_ts, off) in changes {
        if change_ts <= ts {
            active = off;
        } else {
            break;
        }
    }
    active
}

fn fixed_offset(secs: i32) -> FixedOffset {
    FixedOffset::east_opt(secs).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap())
}

/// Computes Time-of-Use energy cost across `[t0, t1)` energy spans by splitting each span at
/// local tariff boundaries, midnight/weekday transitions, and DST offset transitions in `offset_changes`.
pub fn compute_tou_cost_spans(
    spans: &[(DateTime<Utc>, DateTime<Utc>, f64)],
    rules: &[TariffRule],
    fallback_per_kwh: Option<f64>,
    offset_changes: &[(DateTime<Utc>, i32)],
) -> f64 {
    let fb = fallback_per_kwh.unwrap_or(0.0);

    let mut cut_mins: Vec<i16> = Vec::with_capacity(rules.len() * 2 + 1);
    cut_mins.push(0);
    for r in rules {
        if (0..1440).contains(&r.start_minute) {
            cut_mins.push(r.start_minute);
        }
        if (0..1440).contains(&r.end_minute) {
            cut_mins.push(r.end_minute);
        }
    }
    cut_mins.sort_unstable();
    cut_mins.dedup();

    let price_at = |ts: DateTime<Utc>| -> f64 {
        let local = ts.with_timezone(&fixed_offset(offset_at(offset_changes, ts)));
        rules
            .iter()
            .find(|r| rule_matches(local, r))
            .map(|r| r.cost_per_kwh)
            .unwrap_or(fb)
    };

    let mut total = 0.0;
    for &(t0, t1, kwh) in spans {
        if !kwh.is_finite() || kwh <= 0.0 {
            continue;
        }
        let total_ms = (t1 - t0).num_milliseconds();
        if total_ms <= 0 {
            total += kwh * price_at(t0);
            continue;
        }

        // First split at any DST offset transition inside (t0, t1)
        let mut dst_cuts = Vec::with_capacity(4);
        dst_cuts.push(t0);
        for &(chg_ts, _) in offset_changes {
            if t0 < chg_ts && chg_ts < t1 {
                dst_cuts.push(chg_ts);
            }
        }
        dst_cuts.push(t1);
        dst_cuts.sort_unstable();
        dst_cuts.dedup();

        // Within each constant-offset segment, split at local midnight & rule minutes
        let mut all_cuts = dst_cuts.clone();
        for seg in dst_cuts.windows(2) {
            let a = seg[0];
            let b = seg[1];
            let off_secs = offset_at(offset_changes, a);
            let off = fixed_offset(off_secs);
            let local_a = a.with_timezone(&off);
            let local_b = b.with_timezone(&off);
            let mut day = local_a.date_naive();
            let end_day = local_b.date_naive();
            const MAX_TOU_SPAN_DAYS: u32 = 366 * 2;
            let mut days_visited: u32 = 0;
            while day <= end_day && days_visited < MAX_TOU_SPAN_DAYS {
                days_visited += 1;
                for &m in &cut_mins {
                    let h = (m / 60) as u32;
                    let min = (m % 60) as u32;
                    if let Some(local_naive) = day.and_hms_opt(h, min, 0) {
                        let cand_utc = DateTime::<Utc>::from_naive_utc_and_offset(
                            local_naive - Duration::seconds(i64::from(off_secs)),
                            Utc,
                        );
                        if a < cand_utc && cand_utc < b {
                            all_cuts.push(cand_utc);
                        }
                    }
                }
                match day.succ_opt() {
                    Some(next) => day = next,
                    None => break,
                }
            }
        }
        all_cuts.sort_unstable();
        all_cuts.dedup();

        let total_ms_f = total_ms as f64;
        for w in all_cuts.windows(2) {
            let sub_ms = (w[1] - w[0]).num_milliseconds();
            if sub_ms <= 0 {
                continue;
            }
            let frac = sub_ms as f64 / total_ms_f;
            total += kwh * frac * price_at(w[0]);
        }
    }
    total
}

/// Computes Time-of-Use energy cost across point `(utc_timestamp, delta_kwh)` samples.
pub fn compute_tou_cost(
    samples: &[(DateTime<Utc>, f64)],
    rules: &[TariffRule],
    fallback_per_kwh: Option<f64>,
    tz_offset_secs: i32,
) -> f64 {
    let spans: Vec<(DateTime<Utc>, DateTime<Utc>, f64)> =
        samples.iter().map(|&(ts, kwh)| (ts, ts, kwh)).collect();
    let changes = [(DateTime::<Utc>::MIN_UTC, tz_offset_secs)];
    compute_tou_cost_spans(&spans, rules, fallback_per_kwh, &changes)
}

fn rule_matches(local_dt: DateTime<FixedOffset>, rule: &TariffRule) -> bool {
    let wd = local_dt.weekday().num_days_from_monday() as i16;
    let m = (local_dt.hour() * 60 + local_dt.minute()) as i16;
    if rule.start_minute == rule.end_minute {
        (rule.days_mask & (1 << wd)) != 0
    } else if rule.start_minute < rule.end_minute {
        (rule.days_mask & (1 << wd)) != 0 && m >= rule.start_minute && m < rule.end_minute
    } else if m >= rule.start_minute {
        (rule.days_mask & (1 << wd)) != 0
    } else if m < rule.end_minute {
        let prev_wd = (wd + 6) % 7;
        (rule.days_mask & (1 << prev_wd)) != 0
    } else {
        false
    }
}

pub async fn list_geofence_tariffs(pool: &PgPool, geofence_id: i32) -> Result<Vec<TariffRule>> {
    let has_table: bool =
        sqlx::query_scalar("SELECT to_regclass('public.tm_geofence_tariffs') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if !has_table {
        return Ok(Vec::new());
    }
    list_geofence_tariffs_exec(pool, geofence_id).await
}

async fn list_geofence_tariffs_exec<'e, E>(exec: E, geofence_id: i32) -> Result<Vec<TariffRule>>
where
    E: sqlx::PgExecutor<'e>,
{
    let rows = sqlx::query(
        "SELECT id, geofence_id, label, start_minute, end_minute,
                cost_per_kwh::float8 AS cost_per_kwh, days_mask
         FROM public.tm_geofence_tariffs
         WHERE geofence_id = $1
         ORDER BY start_minute ASC, id ASC",
    )
    .bind(geofence_id)
    .fetch_all(exec)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(TariffRule {
            id: r.try_get("id")?,
            geofence_id: r.try_get("geofence_id")?,
            label: r.try_get("label")?,
            start_minute: r.try_get("start_minute")?,
            end_minute: r.try_get("end_minute")?,
            cost_per_kwh: r.try_get("cost_per_kwh")?,
            days_mask: r.try_get("days_mask")?,
        });
    }
    Ok(out)
}

/// Validates that no two Time-of-Use rules overlap on the same weekday and minute.
pub fn validate_tou_rules(rules: &[TariffRuleInput]) -> Result<()> {
    // 7 days * 1440 minutes = 10,080 booleans (stack-allocated, 10 KB, O(1) exact check)
    let mut covered = [false; 7 * 1440];

    for (idx, r) in rules.iter().enumerate() {
        let end_norm = if r.end_minute == 1440 { 0 } else { r.end_minute };
        if !(0..1440).contains(&r.start_minute) || !(0..1440).contains(&end_norm) {
            return Err(DbError::Config(format!(
                "rule #{}: start_minute and end_minute must be in 0..1439",
                idx + 1
            )));
        }
        if r.start_minute == end_norm && r.start_minute != 0 {
            return Err(DbError::Config(format!(
                "rule #{}: start_minute and end_minute cannot be identical unless 00:00-00:00 (24h)",
                idx + 1
            )));
        }
        if !r.cost_per_kwh.is_finite() || r.cost_per_kwh < 0.0 {
            return Err(DbError::Config(format!(
                "rule #{}: cost_per_kwh must be a finite non-negative number",
                idx + 1
            )));
        }
        if r.days_mask <= 0 || r.days_mask > 127 {
            return Err(DbError::Config(format!(
                "rule #{}: days_mask must enable at least one weekday bit (1..127)",
                idx + 1
            )));
        }

        for wd in 0..7usize {
            if (r.days_mask & (1 << wd)) == 0 {
                continue;
            }
            let segments: [(usize, usize, usize); 2] = if r.start_minute == 0 && end_norm == 0 {
                [(wd, 0, 1440), (wd, 0, 0)]
            } else if r.start_minute < end_norm {
                [(wd, r.start_minute as usize, end_norm as usize), (wd, 0, 0)]
            } else {
                [
                    (wd, r.start_minute as usize, 1440),
                    ((wd + 1) % 7, 0, end_norm as usize),
                ]
            };
            for (d, s, e) in segments {
                for m in s..e {
                    let slot = d * 1440 + m;
                    if covered[slot] {
                        return Err(DbError::Config(format!(
                            "rule #{} overlaps with an earlier Time-of-Use rule at {:02}:{:02}",
                            idx + 1,
                            m / 60,
                            m % 60
                        )));
                    }
                    covered[slot] = true;
                }
            }
        }
    }
    Ok(())
}

pub async fn replace_geofence_tariffs(
    pool: &PgPool,
    geofence_id: i32,
    rules: &[TariffRuleInput],
) -> Result<Vec<TariffRule>> {
    validate_tou_rules(rules)?;
    ensure_tou_tariff_schema(pool).await?;

    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM public.tm_geofence_tariffs WHERE geofence_id = $1")
        .bind(geofence_id)
        .execute(&mut *tx)
        .await?;

    for rule in rules {
        let start_m = rule.start_minute.clamp(0, 1439);
        let end_norm = if rule.end_minute == 1440 {
            0
        } else {
            rule.end_minute.clamp(0, 1439)
        };
        let mask = rule.days_mask & 127;
        let rate = Decimal::from_f64(rule.cost_per_kwh).unwrap_or(Decimal::ZERO);
        sqlx::query(
            "INSERT INTO public.tm_geofence_tariffs
                (geofence_id, label, start_minute, end_minute, cost_per_kwh, days_mask)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(geofence_id)
        .bind(rule.label.trim())
        .bind(start_m)
        .bind(end_norm)
        .bind(rate)
        .bind(mask)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    list_geofence_tariffs(pool, geofence_id).await
}

/// Applies Time-of-Use tariff pricing to a completed charging process using a fixed UTC offset.
pub async fn apply_tou_cost_for_charge(
    pool: &PgPool,
    charging_process_id: i32,
    tz_offset_secs: i32,
) -> Result<Option<f64>> {
    let (cost_opt, _) = apply_tou_cost_for_charge_with_ctx(
        pool,
        charging_process_id,
        &ResolvedTz::Fixed(tz_offset_secs),
        None,
    )
    .await?;
    Ok(cost_opt)
}

/// Applies Time-of-Use tariff pricing using a configured TZ string (fixed offset or PostgreSQL IANA zone).
pub async fn apply_tou_cost_for_charge_in_tz(
    pool: &PgPool,
    charging_process_id: i32,
    tz: &str,
) -> Result<Option<f64>> {
    let resolved = resolve_tz(pool, tz).await?;
    let (cost_opt, _) = apply_tou_cost_for_charge_with_ctx(pool, charging_process_id, &resolved, None).await?;
    Ok(cost_opt)
}

struct TouBatchCtx<'a> {
    has_tariffs: bool,
    has_manual: bool,
    rules: &'a [TariffRule],
    offset_window: Option<OffsetWindow<'a>>,
}

async fn apply_tou_cost_for_charge_with_ctx(
    pool: &PgPool,
    charging_process_id: i32,
    tz: &ResolvedTz,
    batch_ctx: Option<&TouBatchCtx<'_>>,
) -> Result<(Option<f64>, bool)> {
    let mut tx = pool.begin().await?;
    let has_tariffs = match batch_ctx {
        Some(ctx) => ctx.has_tariffs,
        None => {
            sqlx::query_scalar("SELECT to_regclass('public.tm_geofence_tariffs') IS NOT NULL")
                .fetch_one(&mut *tx)
                .await?
        }
    };
    if !has_tariffs && batch_ctx.is_none_or(|c| c.rules.is_empty()) {
        return Ok((None, false));
    }
    let has_manual = match batch_ctx {
        Some(ctx) => ctx.has_manual,
        None => {
            sqlx::query_scalar("SELECT to_regclass('public.tm_manual_charge_costs') IS NOT NULL")
                .fetch_one(&mut *tx)
                .await?
        }
    };
    let cp_sql = if has_manual {
        "SELECT
            cp.geofence_id,
            (cp.end_date IS NOT NULL) AS is_completed,
            cp.duration_min,
            cp.charge_energy_used::float8 AS energy_used,
            cp.charge_energy_added::float8 AS energy_added,
            cs.free_supercharging,
            EXISTS (
                SELECT 1 FROM public.tm_manual_charge_costs m
                WHERE m.charging_process_id = cp.id
            ) AS is_manual_cost,
            g.cost_per_unit::float8 AS cost_per_unit,
            g.session_fee::float8 AS session_fee,
            g.billing_type
         FROM public.charging_processes cp
         JOIN public.cars c ON c.id = cp.car_id
         JOIN public.car_settings cs ON cs.id = c.settings_id
         LEFT JOIN public.geofences g ON g.id = cp.geofence_id
         WHERE cp.id = $1
         FOR NO KEY UPDATE OF cp"
    } else {
        "SELECT
            cp.geofence_id,
            (cp.end_date IS NOT NULL) AS is_completed,
            cp.duration_min,
            cp.charge_energy_used::float8 AS energy_used,
            cp.charge_energy_added::float8 AS energy_added,
            cs.free_supercharging,
            false AS is_manual_cost,
            g.cost_per_unit::float8 AS cost_per_unit,
            g.session_fee::float8 AS session_fee,
            g.billing_type
         FROM public.charging_processes cp
         JOIN public.cars c ON c.id = cp.car_id
         JOIN public.car_settings cs ON cs.id = c.settings_id
         LEFT JOIN public.geofences g ON g.id = cp.geofence_id
         WHERE cp.id = $1
         FOR NO KEY UPDATE OF cp"
    };
    let cp_row = sqlx::query(cp_sql)
        .bind(charging_process_id)
        .fetch_optional(&mut *tx)
        .await?;

    let Some(cp) = cp_row else {
        return Ok((None, false));
    };
    let is_completed: bool = cp.try_get("is_completed")?;
    let is_manual_cost: bool = cp.try_get("is_manual_cost")?;
    if !is_completed || is_manual_cost {
        return Ok((None, false));
    }
    let Some(geofence_id) = cp.try_get::<Option<i32>, _>("geofence_id")? else {
        return Ok((None, false));
    };
    let billing: Option<BillingType> = cp.try_get("billing_type")?;
    if billing == Some(BillingType::PerMinute) {
        return Ok((None, false));
    }

    let owned_rules;
    let rules = match batch_ctx {
        Some(ctx) => ctx.rules,
        None => {
            if !has_tariffs {
                return Ok((None, false));
            }
            owned_rules = list_geofence_tariffs_exec(&mut *tx, geofence_id).await?;
            &owned_rules
        }
    };
    if rules.is_empty() {
        return Ok((None, false));
    }

    let free_sc: bool = cp.try_get("free_supercharging")?;
    if free_sc {
        let is_supercharger: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM public.charges
                 WHERE charging_process_id = $1
                   AND charger_power > 0
                   AND (fast_charger_brand = 'Tesla' OR fast_charger_type LIKE 'Tesla%')
             )",
        )
        .bind(charging_process_id)
        .fetch_one(&mut *tx)
        .await?;
        if is_supercharger {
            let res = sqlx::query(
                "UPDATE public.charging_processes
                 SET cost = 0
                 WHERE id = $1 AND cost IS DISTINCT FROM 0",
            )
            .bind(charging_process_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok((Some(0.0), res.rows_affected() > 0));
        }
    }

    let sample_rows = sqlx::query(
        "SELECT
            (date AT TIME ZONE 'UTC') AS utc_dt,
            charger_power::float8 AS pwr_kw,
            charge_energy_added::float8 AS added_kwh
         FROM public.charges
         WHERE charging_process_id = $1
         ORDER BY date ASC, id ASC",
    )
    .bind(charging_process_id)
    .fetch_all(&mut *tx)
    .await?;

    let mut spans: Vec<(DateTime<Utc>, DateTime<Utc>, f64)> =
        Vec::with_capacity(sample_rows.len().max(1));
    let mut prev_dt: Option<DateTime<Utc>> = None;
    let mut prev_pwr: Option<f64> = None;
    let mut prev_added: Option<f64> = None;
    let mut first_dt: Option<DateTime<Utc>> = None;
    let mut last_dt: Option<DateTime<Utc>> = None;
    let mut raw_sum = 0.0f64;

    for r in sample_rows {
        let dt: DateTime<Utc> = r.try_get("utc_dt")?;
        first_dt.get_or_insert(dt);
        last_dt = Some(dt);
        let pwr_kw: Option<f64> = r.try_get("pwr_kw")?;
        let added: Option<f64> = r.try_get("added_kwh")?;
        if let Some(t0) = prev_dt {
            let dt_h = (dt - t0).num_milliseconds() as f64 / 3_600_000.0;
            let avg_pwr = match (prev_pwr, pwr_kw) {
                (Some(p0), Some(p1)) if p0 >= 0.0 && p1 >= 0.0 && (p0 > 0.0 || p1 > 0.0) => {
                    Some(0.5 * (p0 + p1))
                }
                (_, Some(p1)) if p1 > 0.0 => Some(p1),
                (Some(p0), _) if p0 > 0.0 => Some(p0),
                _ => None,
            };
            let kwh = if let Some(p) = avg_pwr.filter(|_| dt_h > 0.0 && dt_h < 1.0) {
                p * dt_h
            } else if let (Some(a0), Some(a1)) = (prev_added, added) {
                (a1 - a0).max(0.0)
            } else {
                0.0
            };
            if kwh > 0.0 {
                spans.push((t0, dt, kwh));
                raw_sum += kwh;
            }
        }
        prev_dt = Some(dt);
        prev_pwr = pwr_kw;
        if added.is_some() {
            prev_added = added;
        }
    }

    let target_kwh = cp
        .try_get::<Option<f64>, _>("energy_used")?
        .filter(|v| v.is_finite() && *v > 0.0)
        .or_else(|| {
            cp.try_get::<Option<f64>, _>("energy_added")
                .ok()
                .flatten()
                .filter(|v| v.is_finite() && *v > 0.0)
        })
        .unwrap_or(raw_sum);

    if raw_sum <= 0.0 && target_kwh > 0.0 {
        let (start_dt, cp_end_dt): (DateTime<Utc>, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT (start_date AT TIME ZONE 'UTC'), (end_date AT TIME ZONE 'UTC')
             FROM public.charging_processes WHERE id = $1",
        )
        .bind(charging_process_id)
        .fetch_one(&mut *tx)
        .await?;
        let end_dt = last_dt.or(cp_end_dt).unwrap_or(start_dt).max(start_dt);
        first_dt = Some(start_dt);
        last_dt = Some(end_dt);
        spans.push((start_dt, end_dt, target_kwh));
    } else if raw_sum <= 0.0 && first_dt.is_none() {
        let (start_dt, cp_end_dt): (DateTime<Utc>, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT (start_date AT TIME ZONE 'UTC'), (end_date AT TIME ZONE 'UTC')
             FROM public.charging_processes WHERE id = $1",
        )
        .bind(charging_process_id)
        .fetch_one(&mut *tx)
        .await?;
        let duration_min = cp.try_get::<Option<i16>, _>("duration_min")?.unwrap_or(0);
        if target_kwh <= 0.0 && raw_sum <= 0.0 && duration_min <= 0 {
            return Ok((None, false));
        }
        let end_dt = cp_end_dt.unwrap_or(start_dt).max(start_dt);
        first_dt = Some(start_dt);
        last_dt = Some(end_dt);
    } else if raw_sum > 0.0 && target_kwh > 0.0 {
        let scale = target_kwh / raw_sum;
        for (_, _, kwh) in &mut spans {
            *kwh *= scale;
        }
    }

    let (min_utc, max_utc) = match (first_dt, last_dt) {
        (Some(a), Some(b)) => (a, b.max(a)),
        _ => return Ok((None, false)),
    };
    let owned_offsets;
    let offset_changes: &[(DateTime<Utc>, i32)] = match batch_ctx.and_then(|c| c.offset_window) {
        Some((pre, w_min, w_max)) if min_utc >= w_min && max_utc <= w_max => pre,
        _ => {
            owned_offsets = load_offset_changes(&mut *tx, tz, min_utc, max_utc).await?;
            &owned_offsets
        }
    };

    let fallback = cp.try_get::<Option<f64>, _>("cost_per_unit")?;
    let session_fee = cp.try_get::<Option<f64>, _>("session_fee")?.unwrap_or(0.0);
    let effective_fee = if target_kwh > 0.0
        || raw_sum > 0.0
        || cp.try_get::<Option<i16>, _>("duration_min")?.unwrap_or(0) > 0
    {
        session_fee
    } else {
        0.0
    };
    let energy_cost = compute_tou_cost_spans(&spans, rules, fallback, offset_changes);
    let raw_total = energy_cost + effective_fee;

    if let Some(dec_val) = Decimal::from_f64(raw_total).map(|d| d.round_dp(2)) {
        let dec = dec_val
            .to_f64()
            .unwrap_or(((raw_total * 100.0).round()) / 100.0);
        let res = sqlx::query(
            "UPDATE public.charging_processes
             SET cost = $1
             WHERE id = $2 AND cost IS DISTINCT FROM $1",
        )
        .bind(dec_val)
        .bind(charging_process_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok((Some(dec), res.rows_affected() > 0));
    }
    tx.commit().await?;
    Ok((None, false))
}

#[derive(Clone, Debug)]
struct BatchChargeMeta {
    id: i32,
    start_utc: DateTime<Utc>,
    end_utc: DateTime<Utc>,
    duration_min: Option<i16>,
    energy_used: Option<f64>,
    energy_added: Option<f64>,
    free_supercharging: bool,
    is_supercharger: bool,
    cost_per_unit: Option<f64>,
    session_fee: Option<f64>,
    billing_type: Option<BillingType>,
}

#[derive(Clone, Copy, Debug)]
struct ChargeSamplePt {
    utc_dt: DateTime<Utc>,
    pwr_kw: Option<f64>,
    added_kwh: Option<f64>,
}

#[allow(clippy::type_complexity)]
fn prepare_session_tou_spans(
    meta: &BatchChargeMeta,
    samples: &[ChargeSamplePt],
) -> Option<(Vec<(DateTime<Utc>, DateTime<Utc>, f64)>, DateTime<Utc>, DateTime<Utc>, f64)> {
    if meta.billing_type == Some(BillingType::PerMinute) {
        return None;
    }
    let mut spans: Vec<(DateTime<Utc>, DateTime<Utc>, f64)> =
        Vec::with_capacity(samples.len().max(1));
    let mut prev_dt: Option<DateTime<Utc>> = None;
    let mut prev_pwr: Option<f64> = None;
    let mut prev_added: Option<f64> = None;
    let mut first_dt: Option<DateTime<Utc>> = None;
    let mut last_dt: Option<DateTime<Utc>> = None;
    let mut raw_sum = 0.0f64;

    for s in samples {
        let dt = s.utc_dt;
        first_dt.get_or_insert(dt);
        last_dt = Some(dt);
        if let Some(t0) = prev_dt {
            let dt_h = (dt - t0).num_milliseconds() as f64 / 3_600_000.0;
            let avg_pwr = match (prev_pwr, s.pwr_kw) {
                (Some(p0), Some(p1)) if p0 >= 0.0 && p1 >= 0.0 && (p0 > 0.0 || p1 > 0.0) => {
                    Some(0.5 * (p0 + p1))
                }
                (_, Some(p1)) if p1 > 0.0 => Some(p1),
                (Some(p0), _) if p0 > 0.0 => Some(p0),
                _ => None,
            };
            let kwh = if let Some(p) = avg_pwr.filter(|_| dt_h > 0.0 && dt_h < 1.0) {
                p * dt_h
            } else if let (Some(a0), Some(a1)) = (prev_added, s.added_kwh) {
                (a1 - a0).max(0.0)
            } else {
                0.0
            };
            if kwh > 0.0 {
                spans.push((t0, dt, kwh));
                raw_sum += kwh;
            }
        }
        prev_dt = Some(dt);
        prev_pwr = s.pwr_kw;
        if s.added_kwh.is_some() {
            prev_added = s.added_kwh;
        }
    }

    let target_kwh = meta
        .energy_used
        .filter(|v| v.is_finite() && *v > 0.0)
        .or_else(|| meta.energy_added.filter(|v| v.is_finite() && *v > 0.0))
        .unwrap_or(raw_sum);

    if raw_sum <= 0.0 && target_kwh > 0.0 {
        let end_dt = last_dt.unwrap_or(meta.end_utc).max(meta.start_utc);
        first_dt = Some(meta.start_utc);
        last_dt = Some(end_dt);
        spans.push((meta.start_utc, end_dt, target_kwh));
    } else if raw_sum <= 0.0 && first_dt.is_none() {
        let duration_min = meta.duration_min.unwrap_or(0);
        if target_kwh <= 0.0 && raw_sum <= 0.0 && duration_min <= 0 {
            return None;
        }
        let end_dt = meta.end_utc.max(meta.start_utc);
        first_dt = Some(meta.start_utc);
        last_dt = Some(end_dt);
    } else if raw_sum > 0.0 && target_kwh > 0.0 {
        let scale = target_kwh / raw_sum;
        for (_, _, kwh) in &mut spans {
            *kwh *= scale;
        }
    }

    let (min_utc, max_utc) = match (first_dt, last_dt) {
        (Some(a), Some(b)) => (a, b.max(a)),
        _ => return None,
    };
    let effective_fee = if target_kwh > 0.0 || raw_sum > 0.0 || meta.duration_min.unwrap_or(0) > 0
    {
        meta.session_fee.unwrap_or(0.0)
    } else {
        0.0
    };
    Some((spans, min_utc, max_utc, effective_fee))
}

/// Prices a batch of charging processes for a single geofence inside one transaction
/// (2 batch reads + 1 `UNNEST` `UPDATE`, replacing N+1 sequential transactions).
async fn apply_tou_costs_batch(
    pool: &PgPool,
    geofence_id: i32,
    candidate_ids: &[i32],
    only_null_cost: bool,
    tz: &ResolvedTz,
    ctx: &TouBatchCtx<'_>,
) -> Result<u64> {
    if candidate_ids.is_empty() || ctx.rules.is_empty() {
        return Ok(0);
    }
    let mut sorted_ids = candidate_ids.to_vec();
    sorted_ids.sort_unstable();
    sorted_ids.dedup();

    let mut tx = pool.begin().await?;
    let null_clause = if only_null_cost { " AND cp.cost IS NULL" } else { "" };
    let manual_clause = if ctx.has_manual {
        " AND NOT EXISTS (SELECT 1 FROM public.tm_manual_charge_costs m WHERE m.charging_process_id = cp.id)"
    } else {
        ""
    };
    let meta_sql = format!(
        "SELECT
            cp.id,
            (cp.start_date AT TIME ZONE 'UTC') AS start_utc,
            (cp.end_date AT TIME ZONE 'UTC') AS end_utc,
            cp.duration_min,
            cp.charge_energy_used::float8 AS energy_used,
            cp.charge_energy_added::float8 AS energy_added,
            cs.free_supercharging,
            CASE
                WHEN cs.free_supercharging THEN EXISTS (
                    SELECT 1 FROM public.charges ch
                    WHERE ch.charging_process_id = cp.id
                      AND ch.charger_power > 0
                      AND (ch.fast_charger_brand = 'Tesla' OR ch.fast_charger_type LIKE 'Tesla%')
                )
                ELSE false
            END AS is_supercharger,
            g.cost_per_unit::float8 AS cost_per_unit,
            g.session_fee::float8 AS session_fee,
            g.billing_type
         FROM public.charging_processes cp
         JOIN public.cars c ON c.id = cp.car_id
         JOIN public.car_settings cs ON cs.id = c.settings_id
         LEFT JOIN public.geofences g ON g.id = cp.geofence_id
         WHERE cp.id = ANY($1)
           AND cp.geofence_id = $2
           AND cp.end_date IS NOT NULL{null_clause}{manual_clause}
         ORDER BY cp.id ASC
         FOR NO KEY UPDATE OF cp"
    );
    let meta_rows = sqlx::query(&meta_sql)
        .bind(&sorted_ids)
        .bind(geofence_id)
        .fetch_all(&mut *tx)
        .await?;
    if meta_rows.is_empty() {
        return Ok(0);
    }

    let mut metas = Vec::with_capacity(meta_rows.len());
    let mut need_samples_ids = Vec::with_capacity(meta_rows.len());
    for r in meta_rows {
        let meta = BatchChargeMeta {
            id: r.try_get("id")?,
            start_utc: r.try_get("start_utc")?,
            end_utc: r.try_get("end_utc")?,
            duration_min: r.try_get("duration_min")?,
            energy_used: r.try_get("energy_used")?,
            energy_added: r.try_get("energy_added")?,
            free_supercharging: r.try_get("free_supercharging")?,
            is_supercharger: r.try_get("is_supercharger")?,
            cost_per_unit: r.try_get("cost_per_unit")?,
            session_fee: r.try_get("session_fee")?,
            billing_type: r.try_get("billing_type")?,
        };
        if !(meta.free_supercharging && meta.is_supercharger)
            && meta.billing_type != Some(BillingType::PerMinute)
        {
            need_samples_ids.push(meta.id);
        }
        metas.push(meta);
    }

    let mut samples_by_cp: std::collections::HashMap<i32, Vec<ChargeSamplePt>> =
        std::collections::HashMap::with_capacity(need_samples_ids.len());
    if !need_samples_ids.is_empty() {
        let sample_rows = sqlx::query(
            "SELECT
                charging_process_id,
                (date AT TIME ZONE 'UTC') AS utc_dt,
                charger_power::float8 AS pwr_kw,
                charge_energy_added::float8 AS added_kwh
             FROM public.charges
             WHERE charging_process_id = ANY($1)
             ORDER BY charging_process_id ASC, date ASC, id ASC",
        )
        .bind(&need_samples_ids)
        .fetch_all(&mut *tx)
        .await?;
        for sr in sample_rows {
            let cid: i32 = sr.try_get("charging_process_id")?;
            samples_by_cp.entry(cid).or_default().push(ChargeSamplePt {
                utc_dt: sr.try_get("utc_dt")?,
                pwr_kw: sr.try_get("pwr_kw")?,
                added_kwh: sr.try_get("added_kwh")?,
            });
        }
    }

    let mut upd_ids: Vec<i32> = Vec::with_capacity(metas.len());
    let mut upd_costs: Vec<Decimal> = Vec::with_capacity(metas.len());
    for meta in &metas {
        if meta.free_supercharging && meta.is_supercharger {
            upd_ids.push(meta.id);
            upd_costs.push(Decimal::ZERO);
            continue;
        }
        let samples = samples_by_cp.get(&meta.id).map(Vec::as_slice).unwrap_or(&[]);
        let Some((spans, min_utc, max_utc, effective_fee)) =
            prepare_session_tou_spans(meta, samples)
        else {
            continue;
        };
        let owned_offsets;
        let offset_changes: &[(DateTime<Utc>, i32)] = match ctx.offset_window {
            Some((pre, w_min, w_max)) if min_utc >= w_min && max_utc <= w_max => pre,
            _ => {
                owned_offsets = load_offset_changes(&mut *tx, tz, min_utc, max_utc).await?;
                &owned_offsets
            }
        };
        let raw_total =
            compute_tou_cost_spans(&spans, ctx.rules, meta.cost_per_unit, offset_changes) + effective_fee;
        if let Some(dec_val) = Decimal::from_f64(raw_total).map(|d| d.round_dp(2)) {
            upd_ids.push(meta.id);
            upd_costs.push(dec_val);
        }
    }

    if upd_ids.is_empty() {
        tx.commit().await?;
        return Ok(0);
    }
    let res = sqlx::query(
        "UPDATE public.charging_processes cp
         SET cost = u.new_cost
         FROM UNNEST($1::int4[], $2::numeric[]) AS u(id, new_cost)
         WHERE cp.id = u.id
           AND cp.cost IS DISTINCT FROM u.new_cost",
    )
    .bind(&upd_ids)
    .bind(&upd_costs)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(res.rows_affected())
}

pub async fn recalculate_geofence_tou_costs(
    pool: &PgPool,
    geofence_id: i32,
    tz_offset_secs: i32,
) -> Result<u64> {
    recalculate_geofence_tou_costs_with_tz(pool, geofence_id, &ResolvedTz::Fixed(tz_offset_secs))
        .await
}

pub async fn recalculate_geofence_tou_costs_in_tz(
    pool: &PgPool,
    geofence_id: i32,
    tz: &str,
) -> Result<u64> {
    let resolved = resolve_tz(pool, tz).await?;
    recalculate_geofence_tou_costs_with_tz(pool, geofence_id, &resolved).await
}

/// Prices any unpriced (`cost IS NULL`) completed charging processes at geofences that have TOU rules.
pub async fn backfill_unpriced_geofence_costs_in_tz(pool: &PgPool, tz: &str) -> Result<u64> {
    let has_tariffs: bool =
        sqlx::query_scalar("SELECT to_regclass('public.tm_geofence_tariffs') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if !has_tariffs {
        return Ok(0);
    }
    let has_manual: bool =
        sqlx::query_scalar("SELECT to_regclass('public.tm_manual_charge_costs') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    let resolved = resolve_tz(pool, tz).await?;
    let gids_sql = if has_manual {
        "SELECT DISTINCT t.geofence_id
         FROM public.tm_geofence_tariffs t
         JOIN public.charging_processes cp ON cp.geofence_id = t.geofence_id
         WHERE cp.end_date IS NOT NULL
           AND cp.cost IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM public.tm_manual_charge_costs m
               WHERE m.charging_process_id = cp.id
           )"
    } else {
        "SELECT DISTINCT t.geofence_id
         FROM public.tm_geofence_tariffs t
         JOIN public.charging_processes cp ON cp.geofence_id = t.geofence_id
         WHERE cp.end_date IS NOT NULL
           AND cp.cost IS NULL"
    };
    let gids: Vec<i32> = sqlx::query_scalar(gids_sql).fetch_all(pool).await?;

    let mut updated = 0u64;
    for gid in gids {
        let rules = list_geofence_tariffs(pool, gid).await?;
        if rules.is_empty() {
            continue;
        }
        let ids_sql = if has_manual {
            "SELECT cp.id, (cp.start_date AT TIME ZONE 'UTC'), (cp.end_date AT TIME ZONE 'UTC')
             FROM public.charging_processes cp
             WHERE cp.geofence_id = $1
               AND cp.end_date IS NOT NULL
               AND cp.cost IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM public.tm_manual_charge_costs m
                   WHERE m.charging_process_id = cp.id
               )
             ORDER BY cp.id ASC"
        } else {
            "SELECT cp.id, (cp.start_date AT TIME ZONE 'UTC'), (cp.end_date AT TIME ZONE 'UTC')
             FROM public.charging_processes cp
             WHERE cp.geofence_id = $1
               AND cp.end_date IS NOT NULL
               AND cp.cost IS NULL
             ORDER BY cp.id ASC"
        };
        let rows: Vec<(i32, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(ids_sql)
            .bind(gid)
            .fetch_all(pool)
            .await?;
        if rows.is_empty() {
            continue;
        }
        let b_min = rows.iter().map(|r| r.1).min().unwrap() - Duration::hours(1);
        let b_max = rows.iter().map(|r| r.2).max().unwrap() + Duration::hours(1);
        let pre_off = load_offset_changes_batch(pool, &resolved, b_min, b_max).await?;
        let ids: Vec<i32> = rows.iter().map(|r| r.0).collect();
        let ow = pre_off.as_ref().map(|(v, lo, hi)| (v.as_slice(), *lo, *hi));
        let batch_ctx = TouBatchCtx {
            has_tariffs: true,
            has_manual,
            rules: &rules,
            offset_window: ow,
        };
        updated += apply_tou_costs_batch(pool, gid, &ids, true, &resolved, &batch_ctx).await?;
    }
    Ok(updated)
}

async fn recalculate_geofence_tou_costs_with_tz(
    pool: &PgPool,
    geofence_id: i32,
    tz: &ResolvedTz,
) -> Result<u64> {
    crate::queries::sync_all_geofence_relations(pool).await?;
    let has_manual: bool =
        sqlx::query_scalar("SELECT to_regclass('public.tm_manual_charge_costs') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    let manual_clause = if has_manual {
        "\n                   AND NOT EXISTS (
                       SELECT 1 FROM public.tm_manual_charge_costs m
                       WHERE m.charging_process_id = cp.id
                   )"
    } else {
        ""
    };
    let rules = list_geofence_tariffs(pool, geofence_id).await?;
    if rules.is_empty() {
        let sql = format!(
            "WITH computed AS (
                 SELECT
                     cp.id,
                     CASE
                         WHEN cs.free_supercharging AND EXISTS (
                             SELECT 1 FROM public.charges c
                             WHERE c.charging_process_id = cp.id
                               AND c.charger_power > 0
                               AND (c.fast_charger_brand = 'Tesla' OR c.fast_charger_type LIKE 'Tesla%')
                         ) THEN 0::numeric
                         WHEN g.cost_per_unit IS NULL AND g.session_fee IS NULL THEN NULL
                         WHEN g.billing_type = 'per_kwh' THEN
                             round((
                                 COALESCE(COALESCE(NULLIF(cp.charge_energy_used, 0), cp.charge_energy_added) * g.cost_per_unit, 0)
                                 + CASE
                                       WHEN COALESCE(NULLIF(cp.charge_energy_used, 0), cp.charge_energy_added, 0) > 0
                                         OR COALESCE(cp.duration_min, 0) > 0
                                       THEN COALESCE(g.session_fee, 0)
                                       ELSE 0
                                   END
                             )::numeric, 2)
                         WHEN g.billing_type = 'per_minute' THEN
                             round((
                                 COALESCE(cp.duration_min::numeric * g.cost_per_unit, 0)
                                 + CASE
                                       WHEN COALESCE(cp.duration_min, 0) > 0
                                         OR COALESCE(NULLIF(cp.charge_energy_used, 0), cp.charge_energy_added, 0) > 0
                                       THEN COALESCE(g.session_fee, 0)
                                       ELSE 0
                                   END
                             )::numeric, 2)
                         ELSE cp.cost
                     END AS new_cost
                 FROM public.charging_processes cp
                 JOIN public.geofences g ON g.id = $1
                 JOIN public.cars car ON car.id = cp.car_id
                 JOIN public.car_settings cs ON cs.id = car.settings_id
                 WHERE cp.geofence_id = $1
                   AND cp.end_date IS NOT NULL{manual_clause}
             )
             UPDATE public.charging_processes cp
             SET cost = c.new_cost
             FROM computed c
             WHERE cp.id = c.id
               AND cp.cost IS DISTINCT FROM c.new_cost"
        );
        let res = sqlx::query(&sql)
            .bind(geofence_id)
            .execute(pool)
            .await?;
        return Ok(res.rows_affected());
    }

    let ids_sql = format!(
        "SELECT cp.id, (cp.start_date AT TIME ZONE 'UTC'), (cp.end_date AT TIME ZONE 'UTC')
         FROM public.charging_processes cp
         WHERE cp.geofence_id = $1
           AND cp.end_date IS NOT NULL{manual_clause}
         ORDER BY cp.id ASC"
    );
    let rows: Vec<(i32, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(&ids_sql)
        .bind(geofence_id)
        .fetch_all(pool)
        .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let b_min = rows.iter().map(|r| r.1).min().unwrap() - Duration::hours(1);
    let b_max = rows.iter().map(|r| r.2).max().unwrap() + Duration::hours(1);
    let pre_off = load_offset_changes_batch(pool, tz, b_min, b_max).await?;
    let ids: Vec<i32> = rows.iter().map(|r| r.0).collect();
    let ow = pre_off.as_ref().map(|(v, lo, hi)| (v.as_slice(), *lo, *hi));
    let batch_ctx = TouBatchCtx {
        has_tariffs: true,
        has_manual,
        rules: &rules,
        offset_window: ow,
    };
    apply_tou_costs_batch(pool, geofence_id, &ids, false, tz, &batch_ctx).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn compute_tou_cost_handles_overnight_windows_and_fallback() {
        let rules = vec![
            TariffRule {
                id: 1,
                geofence_id: 1,
                label: "Valley".to_owned(),
                start_minute: 22 * 60, // 22:00
                end_minute: 8 * 60,    // 08:00 (overnight wrap)
                cost_per_kwh: 0.30,
                days_mask: 127,
            },
            TariffRule {
                id: 2,
                geofence_id: 1,
                label: "Peak".to_owned(),
                start_minute: 8 * 60,
                end_minute: 22 * 60,
                cost_per_kwh: 0.65,
                days_mask: 127,
            },
        ];

        // UTC+8: 2026-12-16 15:30 UTC == 23:30 CST (Valley 0.30)
        // UTC+8: 2026-12-17 02:00 UTC == 10:00 CST (Peak 0.65)
        let samples = vec![
            (Utc.with_ymd_and_hms(2026, 12, 16, 15, 30, 0).unwrap(), 10.0),
            (Utc.with_ymd_and_hms(2026, 12, 17, 2, 0, 0).unwrap(), 10.0),
        ];
        let cost = compute_tou_cost(&samples, &rules, Some(0.50), 8 * 3600);
        assert!((cost - 9.50).abs() < 1e-6, "got {cost}");

        // Weekday mask check (only Monday = 1 << 0; 2026-12-17 is Thursday)
        let mon_only = vec![TariffRule {
            id: 3,
            geofence_id: 1,
            label: "Mon".to_owned(),
            start_minute: 0,
            end_minute: 0,
            cost_per_kwh: 0.20,
            days_mask: 1,
        }];
        let fb_cost = compute_tou_cost(&samples[1..2], &mon_only, Some(0.55), 8 * 3600);
        assert!((fb_cost - 5.50).abs() < 1e-6, "got {fb_cost}");
    }

    #[test]
    fn compute_tou_cost_spans_splits_tariff_midnight_weekday_and_dst() {
        // 1. Cross-tariff boundary: 09:45-10:15 (3.0 kWh total), rate 1 before 10:00, rate 3 from 10:00 -> 6.0
        let rules = vec![
            TariffRule {
                id: 1,
                geofence_id: 1,
                label: "Morning".to_owned(),
                start_minute: 0,
                end_minute: 10 * 60,
                cost_per_kwh: 1.0,
                days_mask: 127,
            },
            TariffRule {
                id: 2,
                geofence_id: 1,
                label: "Day".to_owned(),
                start_minute: 10 * 60,
                end_minute: 23 * 60 + 59,
                cost_per_kwh: 3.0,
                days_mask: 127,
            },
        ];
        let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 9, 45, 0).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 6, 1, 10, 15, 0).unwrap();
        let c1 = compute_tou_cost_spans(&[(t0, t1, 3.0)], &rules, Some(3.0), &[(t0, 0)]);
        assert!((c1 - 6.0).abs() < 1e-6, "expected 6.0, got {c1}");

        // 2. Midnight + weekday/weekend split: Friday 23:30 to Saturday 00:30 (6.0 kWh)
        // Monday=bit0 .. Friday=bit4 (16), Saturday=bit5 (32)
        let wk_rules = vec![
            TariffRule {
                id: 3,
                geofence_id: 1,
                label: "Friday".to_owned(),
                start_minute: 0,
                end_minute: 0,
                cost_per_kwh: 0.4,
                days_mask: 1 << 4,
            },
            TariffRule {
                id: 4,
                geofence_id: 1,
                label: "Saturday".to_owned(),
                start_minute: 0,
                end_minute: 0,
                cost_per_kwh: 1.6,
                days_mask: 1 << 5,
            },
        ];
        // 2026-12-18 is Friday
        let f0 = Utc.with_ymd_and_hms(2026, 12, 18, 23, 30, 0).unwrap();
        let s1 = Utc.with_ymd_and_hms(2026, 12, 19, 0, 30, 0).unwrap();
        let c2 = compute_tou_cost_spans(&[(f0, s1, 6.0)], &wk_rules, Some(99.0), &[(f0, 0)]);
        assert!((c2 - 6.0).abs() < 1e-6, "expected 6.0, got {c2}");

        // 3. DST spring-forward: America/New_York on 2026-03-08 06:30Z -> 07:30Z (2.0 kWh)
        // 06:30Z-07:00Z is 01:30-02:00 EST (-5h); at 07:00Z clock springs forward to 03:00 EDT (-4h).
        let dst_rules = vec![
            TariffRule {
                id: 5,
                geofence_id: 1,
                label: "EarlyOffPeak".to_owned(),
                start_minute: 0,
                end_minute: 2 * 60 + 30,
                cost_per_kwh: 1.0,
                days_mask: 127,
            },
            TariffRule {
                id: 6,
                geofence_id: 1,
                label: "PostSpring".to_owned(),
                start_minute: 2 * 60 + 30,
                end_minute: 12 * 60,
                cost_per_kwh: 5.0,
                days_mask: 127,
            },
        ];
        let d0 = Utc.with_ymd_and_hms(2026, 3, 8, 6, 30, 0).unwrap();
        let d1 = Utc.with_ymd_and_hms(2026, 3, 8, 7, 30, 0).unwrap();
        let changes = vec![
            (Utc.with_ymd_and_hms(2026, 3, 8, 6, 0, 0).unwrap(), -18_000),
            (Utc.with_ymd_and_hms(2026, 3, 8, 7, 0, 0).unwrap(), -14_400),
        ];
        let c3 = compute_tou_cost_spans(&[(d0, d1, 2.0)], &dst_rules, Some(99.0), &changes);
        assert!((c3 - 6.0).abs() < 1e-6, "expected 6.0, got {c3}");
    }

    #[test]
    fn validate_tou_rules_detects_overlaps_and_allows_24h_rule() {
        let two_tier = vec![
            TariffRuleInput {
                label: "Valley".to_owned(),
                start_minute: 22 * 60,
                end_minute: 8 * 60,
                cost_per_kwh: 0.31,
                days_mask: 127,
            },
            TariffRuleInput {
                label: "Peak".to_owned(),
                start_minute: 8 * 60,
                end_minute: 22 * 60,
                cost_per_kwh: 0.62,
                days_mask: 127,
            },
        ];
        assert!(validate_tou_rules(&two_tier).is_ok());

        let wk_we_24h = vec![
            TariffRuleInput {
                label: "Weekday 24h".to_owned(),
                start_minute: 0,
                end_minute: 0,
                cost_per_kwh: 0.58,
                days_mask: 31,
            },
            TariffRuleInput {
                label: "Weekend 24h".to_owned(),
                start_minute: 0,
                end_minute: 0,
                cost_per_kwh: 0.32,
                days_mask: 96,
            },
        ];
        assert!(validate_tou_rules(&wk_we_24h).is_ok());

        // Monday overnight 22:00->08:00 spills into Tuesday 00:00..08:00, overlapping Tuesday 06:00->12:00
        let cross_midnight_overlap = vec![
            TariffRuleInput {
                label: "Mon Night".to_owned(),
                start_minute: 22 * 60,
                end_minute: 8 * 60,
                cost_per_kwh: 0.30,
                days_mask: 1 << 0,
            },
            TariffRuleInput {
                label: "Tue Morning".to_owned(),
                start_minute: 6 * 60,
                end_minute: 12 * 60,
                cost_per_kwh: 0.60,
                days_mask: 1 << 1,
            },
        ];
        assert!(validate_tou_rules(&cross_midnight_overlap).is_err());

        let zero_len_non_midnight = vec![TariffRuleInput {
            label: "Invalid".to_owned(),
            start_minute: 8 * 60,
            end_minute: 8 * 60,
            cost_per_kwh: 0.50,
            days_mask: 127,
        }];
        assert!(validate_tou_rules(&zero_len_non_midnight).is_err());
    }

    #[test]
    fn compute_tou_cost_spans_caps_corrupt_multi_year_spans() {
        let t0 = DateTime::parse_from_rfc3339("2010-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = DateTime::parse_from_rfc3339("2090-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let rules = vec![TariffRule {
            id: 1,
            geofence_id: 1,
            label: "Flat".to_owned(),
            start_minute: 0,
            end_minute: 1440,
            cost_per_kwh: 0.50,
            days_mask: 127,
        }];
        let total = compute_tou_cost_spans(&[(t0, t1, 10.0)], &rules, None, &[]);
        assert!(total.is_finite() && (total - 5.0).abs() < 1e-6);
    }

    #[test]
    fn prepare_session_tou_spans_scales_samples_and_handles_empty_or_per_minute() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 16, 1, 0, 0).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 12, 16, 2, 0, 0).unwrap();
        let mut meta = BatchChargeMeta {
            id: 10,
            start_utc: t0,
            end_utc: t1,
            duration_min: Some(60),
            energy_used: Some(22.0),
            energy_added: Some(20.0),
            free_supercharging: false,
            is_supercharger: false,
            cost_per_unit: Some(0.5),
            session_fee: Some(1.5),
            billing_type: Some(BillingType::PerKwh),
        };
        let samples = [
            ChargeSamplePt {
                utc_dt: t0,
                pwr_kw: Some(10.0),
                added_kwh: Some(0.0),
            },
            ChargeSamplePt {
                utc_dt: t0 + Duration::minutes(30),
                pwr_kw: Some(10.0),
                added_kwh: Some(5.0),
            },
            ChargeSamplePt {
                utc_dt: t1,
                pwr_kw: Some(10.0),
                added_kwh: Some(10.0),
            },
        ];
        let (spans, lo, hi, fee) = prepare_session_tou_spans(&meta, &samples).expect("valid spans");
        assert_eq!(spans.len(), 2);
        let kwh_sum: f64 = spans.iter().map(|s| s.2).sum();
        assert!((kwh_sum - 22.0).abs() < 1e-6, "must scale to energy_used=22.0, got {kwh_sum}");
        assert_eq!(lo, t0);
        assert_eq!(hi, t1);
        assert!((fee - 1.5).abs() < 1e-6);

        // PerMinute billing skips ToU override
        meta.billing_type = Some(BillingType::PerMinute);
        assert!(prepare_session_tou_spans(&meta, &samples).is_none());
    }
}
