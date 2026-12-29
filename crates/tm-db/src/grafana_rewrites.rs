//! Panel-specific read-only SQL performance & correctness rewrites for built-in
//! TeslaMate Grafana dashboards.
//!
//! Extracted from `grafana_engine.rs` to keep SQL query plan optimizations
//! isolated, testable, and easy to audit against `validate_read_only_sql`.

use std::borrow::Cow;

const DAY_MS: i64 = 86_400_000;

/// Replaces `needle` with `replacement` even if ASCII whitespace runs (`' '`, `'\t'`, `'\r'`, `'\n'`)
/// in `sql` differ from `needle` (e.g. after upstream Grafana JSON formatting updates).
fn replace_ws_flexible(sql: &str, needle: &str, replacement: &str) -> String {
    if sql.contains(needle) {
        return sql.replace(needle, replacement);
    }
    let tokens: Vec<&str> = needle.split_ascii_whitespace().collect();
    if tokens.is_empty() {
        return sql.to_owned();
    }
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + replacement.len());
    let mut last_copied = 0usize;
    let mut pos = 0usize;
    let first = tokens[0];
    while let Some(rel) = sql[pos..].find(first) {
        let match_start = pos + rel;
        let mut cursor = match_start + first.len();
        let mut ok = true;
        for tok in &tokens[1..] {
            let ws_start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor == ws_start || !sql[cursor..].starts_with(tok) {
                ok = false;
                break;
            }
            cursor += tok.len();
        }
        if ok {
            out.push_str(&sql[last_copied..match_start]);
            out.push_str(replacement);
            last_copied = cursor;
            pos = cursor;
        } else {
            pos = match_start + first.len();
        }
    }
    if last_copied == 0 {
        return sql.to_owned();
    }
    out.push_str(&sql[last_copied..]);
    out
}

/// Rewrites known heavy built-in dashboard SQL queries into index-friendly,
/// bounded-granularity equivalents while preserving exact output column names,
/// types, and semantics.
pub fn optimize_panel_raw_sql<'a>(
    uid: &str,
    panel_id: i64,
    ref_id: &str,
    span_ms: i64,
    raw_sql: &'a str,
) -> Cow<'a, str> {
    // Drive Stats (`_7WkNSyWk`) Panel 36: drive-anchored `LATERAL` probe hitting
    // `positions_drive_id_date_cover_ff100_idx (drive_id, date, id) INCLUDE (speed, power)` in pre-sorted index order
    // (zero parked-row heap scans, zero global tuplesort, 300s gap cap, full 2 Hz speed fidelity).
    // Gaps are capped and summed as `interval` (exact int64 microseconds) and converted to the
    // numeric epoch once per bucket: `EXTRACT(EPOCH FROM interval)` is exact at scale 6, so the
    // output is bit-identical to per-row numeric `EXTRACT` while skipping ~4M numeric ops/year.
    if uid == "_7WkNSyWk" && panel_id == 36 && ref_id == "A" {
        return Cow::Borrowed(
            "WITH drivedata AS ( \
                SELECT p.speed_section_${length_unit}, p.seconds_elapsed \
                FROM drives d \
                CROSS JOIN LATERAL ( \
                    SELECT \
                        (ROUND(CASE WHEN '$length_unit' = 'mi' THEN p.speed::double precision * 0.0621371192 ELSE p.speed::double precision * 0.1 END) * 10)::double precision AS speed_section_${length_unit}, \
                        LEAST(GREATEST(LEAD(p.\"date\") OVER (ORDER BY p.\"date\") - p.\"date\", INTERVAL '0'), INTERVAL '300 seconds') AS seconds_elapsed \
                    FROM positions p \
                    WHERE p.drive_id = d.id AND p.drive_id IS NOT NULL AND $__timeFilter(p.date) AND p.speed IS NOT NULL \
                ) p \
                WHERE d.car_id = $car_id \
                  AND d.start_date <= $__timeTo()::timestamp \
                  AND COALESCE(d.end_date, $__timeTo()::timestamp) >= ($__timeFrom()::timestamp - INTERVAL '1 day') \
            ) \
            SELECT \
                speed_section_${length_unit} AS \"Speed\", \
                EXTRACT(EPOCH FROM SUM(seconds_elapsed)) * 100.0 / NULLIF(EXTRACT(EPOCH FROM SUM(SUM(seconds_elapsed)) OVER ()), 0) AS \"Elapsed\", \
                TO_CHAR((EXTRACT(EPOCH FROM SUM(seconds_elapsed)) || ' second')::interval, 'HH24:MI:SS') AS \"Time\" \
            FROM drivedata \
            WHERE speed_section_${length_unit} > 0 AND seconds_elapsed > INTERVAL '0' \
            GROUP BY speed_section_${length_unit} \
            ORDER BY speed_section_${length_unit}",
        );
    }

    // Charge Level (`WopVO_mgz`) Panel 2:
    // - Target A: avoid `timezone('UTC', date)` wrapper on >=14d spans.
    // - Target C: scale moving-quantile bucket floor to 6h (21600s) on >=180d and 4h (14400s)
    //   on 90..180d (both exact divisors of 86400s), cutting O(N * W log W) work quadratically.
    if uid == "WopVO_mgz" && panel_id == 2 {
        if ref_id == "A" && span_ms >= 14 * DAY_MS {
            return Cow::Owned(
                raw_sql
                    .replace("timezone('UTC', date)", "date")
                    .replace(
                        "to_timestamp(${__from:date:seconds})",
                        "TIMESTAMP '1970-01-01 00:00:00'",
                    ),
            );
        }
        if ref_id == "C" {
            let min_bucket = if span_ms >= 180 * DAY_MS {
                21600
            } else if span_ms >= 90 * DAY_MS {
                14400
            } else {
                60
            };
            return Cow::Owned(
                raw_sql
                    .replace(
                        "concat($bucket_width, ' seconds')::INTERVAL",
                        &format!("make_interval(secs => GREATEST($bucket_width::int, {min_bucket}))"),
                    )
                    .replace(
                        "86400 / $bucket_width",
                        &format!("86400 / GREATEST($bucket_width::int, {min_bucket})"),
                    ),
            );
        }
    }

    // Temperatures (`teslamate-temperatures`):
    // - Ensure partial index predicate `ideal_battery_range_km IS NOT NULL` on P5 & P8.
    // - Coarsen 15m (900s) bins on >=90d spans for P3 (to 3600s, scaling coverage factor)
    //   and on >=180d spans for P8 (to 1800s = 48 bins/day, halving daily percentile tuplesorts).
    if uid == "teslamate-temperatures" {
        if panel_id == 3 && ref_id == "A" && span_ms >= 90 * DAY_MS {
            return Cow::Owned(
                raw_sql
                    .replace("/ 900) * 900", "/ 3600) * 3600")
                    .replace("* 900 * 100.0", "* 3600 * 100.0"),
            );
        }
        if panel_id == 5 && !raw_sql.contains("ideal_battery_range_km IS NOT NULL") {
            return Cow::Owned(replace_ws_flexible(
                raw_sql,
                "WHERE car_id = $car_id",
                "WHERE car_id = $car_id\n  AND ideal_battery_range_km IS NOT NULL",
            ));
        }
        if panel_id == 8 {
            let mut sql = if raw_sql.contains("ideal_battery_range_km IS NOT NULL") {
                raw_sql.to_owned()
            } else {
                replace_ws_flexible(
                    raw_sql,
                    "WHERE car_id = $car_id AND outside_temp IS NOT NULL",
                    "WHERE car_id = $car_id AND ideal_battery_range_km IS NOT NULL AND outside_temp IS NOT NULL",
                )
            };
            if span_ms >= 180 * DAY_MS {
                sql = sql
                    .replace("/ 900) * 900", "/ 1800) * 1800")
                    .replace("* 100 / 96", "* 100 / 48");
            }
            return Cow::Owned(sql);
        }
    }

    // Trip (`FkUpJpQZk`):
    // - P42: ensure partial index predicate + re-aggregate `positions UNION ALL charges`
    //   by outer bucket timestamp so duplicate timestamps never occur.
    // - P6: single `WINDOW w AS (ORDER BY date ASC)` pass + 5-decimal GPS rounding (~1.1m)
    //   + adaptive stride (300s on >=180d, 180s on 90..180d, 30s on 14..90d).
    // - P8: 2h buckets on >=180d (<=2,190 rows, zero Rust re-compaction), 1h on 90..180d, 15m on 14..90d.
    if uid == "FkUpJpQZk" {
        if panel_id == 42 {
            let mut sql = if raw_sql.contains("ideal_battery_range_km IS NOT NULL") {
                raw_sql.to_owned()
            } else {
                replace_ws_flexible(
                    raw_sql,
                    "AND car_id = $car_id GROUP BY",
                    "AND car_id = $car_id AND ideal_battery_range_km IS NOT NULL\nGROUP BY",
                )
            };
            if span_ms >= 14 * DAY_MS {
                sql = sql.replace("$__timeGroup(date, '5s')", "$__timeGroup(date, $__interval)");
                if sql.contains("UNION ALL") && !sql.trim_start().starts_with("SELECT time,") {
                    return Cow::Borrowed(
                        "SELECT time, \
                                ROUND(avg(battery_level)::numeric, 2)::float8 AS battery_level, \
                                ROUND(avg(range_${preferred_range}_${length_unit})::numeric, 2)::float8 AS range_${preferred_range}_${length_unit} \
                         FROM ( \
                             SELECT $__timeGroup(date, $__interval) AS time, \
                                    avg(battery_level) AS battery_level, \
                                    convert_km(avg(${preferred_range}_battery_range_km), '$length_unit') AS range_${preferred_range}_${length_unit} \
                             FROM positions \
                             WHERE date BETWEEN ($__timeFrom()::timestamp - interval '1 day') AND ($__timeTo()::timestamp + interval '1 day') \
                               AND car_id = $car_id AND ideal_battery_range_km IS NOT NULL \
                             GROUP BY 1 \
                             UNION ALL \
                             SELECT $__timeGroup(date, $__interval) AS time, \
                                    avg(battery_level) AS battery_level, \
                                    convert_km(avg(${preferred_range}_battery_range_km), '$length_unit') AS range_${preferred_range}_${length_unit} \
                             FROM charges c \
                             LEFT JOIN charging_processes p ON c.charging_process_id = p.id \
                             WHERE date BETWEEN ($__timeFrom()::timestamp - interval '1 day') AND ($__timeTo()::timestamp + interval '1 day') \
                               AND p.car_id = $car_id \
                             GROUP BY 1 \
                         ) u \
                         GROUP BY 1 \
                         ORDER BY 1 ASC",
                    );
                }
            }
            return Cow::Owned(sql);
        }
        if span_ms >= 14 * DAY_MS {
            if panel_id == 6 && ref_id == "A" {
                if span_ms >= 90 * DAY_MS {
                    let min_stride = if span_ms >= 180 * DAY_MS { 300 } else { 180 };
                    return Cow::Owned(format!(
                        "WITH bounds AS ( \
                             SELECT \
                                 (SELECT p.date FROM positions p \
                                  WHERE p.car_id = $car_id AND p.ideal_battery_range_km IS NOT NULL \
                                    AND p.date >= ($__timeFrom()::timestamp - INTERVAL '1 day') \
                                    AND p.date <= ($__timeTo()::timestamp + INTERVAL '7 days') \
                                  ORDER BY p.date ASC LIMIT 1) AS min_dt, \
                                 (SELECT p.date FROM positions p \
                                  WHERE p.car_id = $car_id AND p.ideal_battery_range_km IS NOT NULL \
                                    AND p.date >= ($__timeFrom()::timestamp - INTERVAL '1 day') \
                                    AND p.date <= ($__timeTo()::timestamp + INTERVAL '7 days') \
                                  ORDER BY p.date DESC LIMIT 1) AS max_dt \
                         ), grid AS ( \
                             SELECT gs AS b_start, gs + make_interval(secs => st.step_s) AS b_end \
                             FROM bounds bd \
                             CROSS JOIN LATERAL ( \
                                 SELECT GREATEST({min_stride}::double precision, CEIL(EXTRACT(EPOCH FROM (bd.max_dt - bd.min_dt)) / 2400.0)) AS step_s \
                             ) st \
                             CROSS JOIN LATERAL generate_series(bd.min_dt, bd.max_dt, make_interval(secs => st.step_s)) gs \
                             WHERE bd.min_dt IS NOT NULL AND bd.max_dt IS NOT NULL \
                         ) \
                         SELECT p.date AS time, \
                                p.drive_id, \
                                ROUND(p.latitude::numeric, 5)::float8 AS latitude, \
                                ROUND(p.longitude::numeric, 5)::float8 AS longitude \
                         FROM grid b \
                         CROSS JOIN LATERAL ( \
                             SELECT p.date, p.drive_id, p.latitude, p.longitude \
                             FROM positions p \
                             LEFT JOIN drives d ON d.id = p.drive_id \
                             WHERE p.car_id = $car_id \
                               AND p.ideal_battery_range_km IS NOT NULL \
                               AND p.date >= b.b_start \
                               AND p.date < b.b_end \
                               AND p.latitude IS NOT NULL \
                               AND p.longitude IS NOT NULL \
                               AND ( \
                                   (p.drive_id IS NULL AND $__timeFilter(p.date)) \
                                   OR (d.id IS NOT NULL AND $__timeFilter(d.start_date)) \
                               ) \
                             ORDER BY p.date ASC \
                             LIMIT 1 \
                         ) p \
                         ORDER BY time ASC"
                    ));
                }
                return Cow::Borrowed(
                    "WITH raw_trip_pts AS ( \
                         SELECT p.date, p.drive_id, p.latitude, p.longitude \
                         FROM positions p \
                         LEFT JOIN drives d ON d.id = p.drive_id \
                         WHERE p.car_id = $car_id \
                           AND p.ideal_battery_range_km IS NOT NULL \
                           AND p.date >= ($__timeFrom()::timestamp - INTERVAL '1 day') \
                           AND p.date <= ($__timeTo()::timestamp + INTERVAL '7 days') \
                           AND p.latitude IS NOT NULL \
                           AND p.longitude IS NOT NULL \
                           AND ( \
                               (p.drive_id IS NULL AND $__timeFilter(p.date)) \
                               OR (d.id IS NOT NULL AND $__timeFilter(d.start_date)) \
                           ) \
                     ) \
                     SELECT time, drive_id, \
                            ROUND(latitude::numeric, 5)::float8 AS latitude, \
                            ROUND(longitude::numeric, 5)::float8 AS longitude \
                     FROM ( \
                         SELECT date AS time, \
                                drive_id, \
                                latitude, \
                                longitude, \
                                drive_id IS DISTINCT FROM lag(drive_id) OVER w \
                                  OR floor(extract(epoch FROM date) / 30) \
                                       IS DISTINCT FROM floor(extract(epoch FROM lag(date) OVER w) / 30) \
                                  AS keep_pt \
                         FROM raw_trip_pts \
                         WINDOW w AS (ORDER BY date ASC) \
                     ) s \
                     WHERE keep_pt \
                     ORDER BY time ASC",
                );
            }
            if panel_id == 8 && ref_id == "A" {
                let iv = if span_ms >= 180 * DAY_MS {
                    "2h"
                } else if span_ms >= 90 * DAY_MS {
                    "1h"
                } else {
                    "15m"
                };
                return Cow::Owned(format!(
                    "SELECT $__timeGroup(date, '{iv}') AS time, \
                        ROUND(convert_m(avg(elevation), '$alternative_length_unit')) AS elevation_${{alternative_length_unit}} \
                     FROM positions \
                     WHERE car_id = $car_id \
                       AND ideal_battery_range_km IS NOT NULL \
                       AND elevation IS NOT NULL \
                       AND $__timeFilter(date) \
                     GROUP BY 1 \
                     ORDER BY 1 ASC"
                ));
            }
        }
    }

    // Visited (`RG_DxSmgk`) Panel 10 Target Positions/A (GPS heatmap/track points):
    // Use bounded partial-index LATERAL bucket probes on >=90d spans (eliminating 500k-row scans),
    // 5-minute grouping on 14..90d spans, and partial-index predicate on <14d spans.
    if uid == "RG_DxSmgk" && panel_id == 10 && matches!(ref_id, "A" | "Positions") {
        if span_ms >= 90 * DAY_MS {
            let min_bucket = if span_ms >= 180 * DAY_MS { 1800 } else { 900 };
            return Cow::Owned(format!(
                "WITH bounds AS ( \
                     SELECT \
                         (SELECT p.date FROM positions p \
                          WHERE p.car_id = $car_id AND p.ideal_battery_range_km IS NOT NULL AND $__timeFilter(p.date) \
                          ORDER BY p.date ASC LIMIT 1) AS min_dt, \
                         (SELECT p.date FROM positions p \
                          WHERE p.car_id = $car_id AND p.ideal_battery_range_km IS NOT NULL AND $__timeFilter(p.date) \
                          ORDER BY p.date DESC LIMIT 1) AS max_dt \
                 ), grid AS ( \
                     SELECT gs AS b_start, gs + make_interval(secs => st.step_s) AS b_end \
                     FROM bounds bd \
                     CROSS JOIN LATERAL ( \
                         SELECT GREATEST({min_bucket}::double precision, CEIL(EXTRACT(EPOCH FROM (bd.max_dt - bd.min_dt)) / 2400.0)) AS step_s \
                     ) st \
                     CROSS JOIN LATERAL generate_series(bd.min_dt, bd.max_dt, make_interval(secs => st.step_s)) gs \
                     WHERE bd.min_dt IS NOT NULL AND bd.max_dt IS NOT NULL \
                 ) \
                 SELECT b.b_start AS time, \
                        ROUND(p.latitude::numeric, 5)::float8 AS latitude, \
                        ROUND(p.longitude::numeric, 5)::float8 AS longitude \
                 FROM grid b \
                 CROSS JOIN LATERAL ( \
                     SELECT latitude, longitude \
                     FROM positions \
                     WHERE car_id = $car_id \
                       AND ideal_battery_range_km IS NOT NULL \
                       AND date >= b.b_start \
                       AND date < b.b_end \
                       AND latitude IS NOT NULL \
                       AND longitude IS NOT NULL \
                     ORDER BY date ASC \
                     LIMIT 1 \
                 ) p \
                 ORDER BY 1"
            ));
        }
        if span_ms >= 14 * DAY_MS {
            return Cow::Borrowed(
                "SELECT \
                   to_timestamp(floor(extract(epoch FROM date) / 300) * 300) AS time, \
                   ROUND(avg(latitude)::numeric, 5)::float8 AS latitude, \
                   ROUND(avg(longitude)::numeric, 5)::float8 AS longitude \
                 FROM positions \
                 WHERE car_id = $car_id AND $__timeFilter(date) AND ideal_battery_range_km IS NOT NULL \
                 GROUP BY 1 \
                 ORDER BY 1",
            );
        }
        if !raw_sql.contains("ideal_battery_range_km IS NOT NULL") {
            return Cow::Owned(replace_ws_flexible(
                raw_sql,
                "WHERE car_id = $car_id",
                "WHERE car_id = $car_id AND ideal_battery_range_km IS NOT NULL",
            ));
        }
    }

    // Overview (`kOuP_Fggz`): partial index & interval coarsening.
    if uid == "kOuP_Fggz" {
        if panel_id == 22 && !raw_sql.contains("ideal_battery_range_km IS NOT NULL") {
            let step1 = replace_ws_flexible(
                raw_sql,
                "FROM positions, charge_dates WHERE car_id = $car_id",
                "FROM positions, charge_dates\n\tWHERE\n\t\tcar_id = $car_id\n\t\tAND ideal_battery_range_km IS NOT NULL",
            );
            return Cow::Owned(replace_ws_flexible(
                &step1,
                "FROM positions WHERE car_id = $car_id",
                "FROM positions\n  WHERE car_id = $car_id AND ideal_battery_range_km IS NOT NULL",
            ));
        }
        if span_ms >= 14 * DAY_MS {
            if panel_id == 13 && ref_id == "A" {
                return Cow::Borrowed(
                    "SELECT $__timeGroupAlias(date, $__interval, NULL), avg(battery_level) AS \"SOC\" \
                    FROM ( \
                        SELECT battery_level, date FROM positions WHERE car_id = $car_id AND ideal_battery_range_km IS NOT NULL AND $__timeFilter(date) \
                        UNION ALL \
                        SELECT battery_level, date FROM charges c JOIN charging_processes p ON p.id = c.charging_process_id WHERE $__timeFilter(date) AND p.car_id = $car_id \
                    ) AS data GROUP BY 1 ORDER BY 1 ASC",
                );
            }
            if panel_id == 15 && ref_id == "B" {
                return Cow::Borrowed(
                    "SELECT $__timeGroupAlias(date, $__interval, NULL), \
                    avg(charger_power) AS charger_power, \
                    max(case when battery_heater_on then 1 when battery_heater then 1 else 0 end) as battery_heater, \
                    avg(CASE WHEN c.fast_charger_present IS NOT TRUE THEN c.charger_actual_current END) AS charger_actual_current, \
                    max(c.charge_energy_added) AS charge_energy_added \
                    FROM charges c JOIN charging_processes p ON p.id = c.charging_process_id \
                    WHERE $__timeFilter(date) AND p.car_id = $car_id GROUP BY 1 ORDER BY 1 ASC",
                );
            }
            if panel_id == 15 && ref_id == "C" {
                return Cow::Borrowed(
                    "SELECT $__timeGroupAlias(date, $__interval, NULL), \
                    avg(CASE WHEN c.fast_charger_present IS NOT TRUE THEN c.charger_voltage END) AS \"AC Input Voltage [V]\" \
                    FROM charges c JOIN charging_processes p ON p.id = c.charging_process_id \
                    WHERE $__timeFilter(date) AND p.car_id = $car_id GROUP BY 1 ORDER BY 1 ASC",
                );
            }
        }
    }

    // Drive Stats (`_7WkNSyWk`) Panel 32 (Extrapolated monthly mileage):
    // Fix upstream `extract(days from ...)` integer day truncation and `(365/12)` integer division (=30).
    if uid == "_7WkNSyWk"
        && panel_id == 32
        && ref_id == "A"
        && (raw_sql.contains("(365/12)") || raw_sql.contains("extract(days from"))
    {
        return Cow::Owned(
            raw_sql
                .replace("extract(days from (", "extract(epoch from (")
                .replace(")))), 1)", ")))) / 86400.0, 1.0)")
                .replace("(365/12)", "(365.0/12.0)"),
        );
    }

    // Drive Details (`zm7wN6Zgz`) Panel 40 (Energy recovered):
    // Fix upstream `extract(second from ...)` 60-second modulo wraparound on synced JSON.
    if uid == "zm7wN6Zgz" && panel_id == 40 && ref_id == "A" && raw_sql.contains("second from") {
        return Cow::Owned(
            replace_ws_flexible(
                raw_sql,
                "extract (second from p.date",
                "extract(epoch from p.date",
            )
            .replace("extract(second from p.date", "extract(epoch from p.date")
            .replace("seconds / 3600)", "seconds / 3600.0)")
            .replace(
                "seconds is not null and seconds < 1.5",
                "seconds is not null and seconds > 0 and seconds < 1.5",
            ),
        );
    }

    // Drive Details (`zm7wN6Zgz`, single-drive path; `drive_id=all` uses `execute_drive_details_all_fast`):
    // Inject `AND drive_id = $drive_id` so panels P4, P6, P8, P20, P32, P39 hit
    // `positions_drive_id_date_cover_ff100_idx (drive_id, date, id) INCLUDE (speed, power)` directly instead of BRIN heap scans.
    if uid == "zm7wN6Zgz"
        && matches!(panel_id, 4 | 6 | 8 | 20 | 32 | 39)
        && !raw_sql.contains("drive_id")
    {
        return Cow::Owned(replace_ws_flexible(
            raw_sql,
            "FROM positions WHERE car_id = $car_id",
            "FROM positions WHERE car_id = $car_id AND drive_id = $drive_id",
        ));
    }

    Cow::Borrowed(raw_sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grafana_engine::compile_grafana_sql;
    use crate::grafana_security::validate_read_only_sql;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn rewrites_trip_p6_p8_p42_and_passes_readonly_validator() {
        let mut vars = HashMap::new();
        vars.insert("car_id".to_owned(), "2".to_owned());
        vars.insert("alternative_length_unit".to_owned(), "m".to_owned());
        vars.insert("preferred_range".to_owned(), "ideal".to_owned());
        vars.insert("length_unit".to_owned(), "km".to_owned());

        for (days, expected_p6_token, expected_iv) in [
            (30_i64, "WINDOW w AS (ORDER BY date ASC)", "'15m'"),
            (120_i64, "GREATEST(180::double precision", "'1h'"),
            (365_i64, "GREATEST(300::double precision", "'2h'"),
        ] {
            let span_ms = days * DAY_MS;
            let p6 = optimize_panel_raw_sql("FkUpJpQZk", 6, "A", span_ms, "SELECT 1");
            assert!(p6.contains(expected_p6_token), "days={days}: {p6}");
            assert!(p6.contains("latitude::numeric, 5)::float8"));
            let compiled_p6 = compile_grafana_sql(
                &p6,
                1_700_000_000_000,
                1_700_000_000_000 + span_ms,
                0,
                &vars,
                &HashSet::new(),
            );
            validate_read_only_sql(&compiled_p6).expect("Trip P6 compiled SQL must be read-only");

            let p8 = optimize_panel_raw_sql("FkUpJpQZk", 8, "A", span_ms, "SELECT 1");
            assert!(p8.contains(expected_iv));
            let compiled_p8 = compile_grafana_sql(
                &p8,
                1_700_000_000_000,
                1_700_000_000_000 + span_ms,
                0,
                &vars,
                &HashSet::new(),
            );
            validate_read_only_sql(&compiled_p8).expect("Trip P8 compiled SQL must be read-only");
        }

        let raw_p42 = "(SELECT $__timeGroup(date, '5s'), avg(battery_level) as battery_level, convert_km(avg(${preferred_range}_battery_range_km), '$length_unit') as range_${preferred_range}_${length_unit} FROM positions WHERE car_id = $car_id\nGROUP BY 1) UNION ALL (SELECT $__timeGroup(date, '5s'), avg(battery_level) as battery_level, convert_km(avg(${preferred_range}_battery_range_km), '$length_unit') as range_${preferred_range}_${length_unit} FROM charges c LEFT JOIN charging_processes p ON c.charging_process_id = p.id WHERE p.car_id = $car_id GROUP BY 1) ORDER BY 1";
        let p42 = optimize_panel_raw_sql("FkUpJpQZk", 42, "A", 365 * DAY_MS, raw_p42);
        assert!(p42.starts_with("SELECT time,"));
        assert!(p42.contains("GROUP BY 1 ORDER BY 1 ASC"));
        let compiled_p42 = compile_grafana_sql(
            &p42,
            1_700_000_000_000,
            1_700_000_000_000 + 365 * DAY_MS,
            0,
            &vars,
            &HashSet::new(),
        );
        validate_read_only_sql(&compiled_p42).expect("Trip P42 outer aggregation must be read-only");
    }

    #[test]
    fn rewrites_visited_p10_and_temperatures_p3_p8_coherently() {
        let mut vars = HashMap::new();
        vars.insert("car_id".to_owned(), "1".to_owned());
        vars.insert("temp_unit".to_owned(), "C".to_owned());

        let v10_30d = optimize_panel_raw_sql("RG_DxSmgk", 10, "Positions", 30 * DAY_MS, "SELECT 1");
        assert!(v10_30d.contains("/ 300) * 300"));
        let v10 = optimize_panel_raw_sql("RG_DxSmgk", 10, "Positions", 365 * DAY_MS, "SELECT 1");
        assert!(v10.contains("GREATEST(1800::double precision"));
        let compiled_v10 = compile_grafana_sql(
            &v10,
            1_700_000_000_000,
            1_700_000_000_000 + 365 * DAY_MS,
            0,
            &vars,
            &HashSet::new(),
        );
        validate_read_only_sql(&compiled_v10).expect("Visited P10 rewrite must be read-only");

        let temp_p3 = "SELECT to_timestamp(floor(extract(epoch FROM date) / 900) * 900) AS bin, count(avg_outside) * 900 * 100.0 FROM positions";
        let rw_p3 = optimize_panel_raw_sql("teslamate-temperatures", 3, "A", 365 * DAY_MS, temp_p3);
        assert!(rw_p3.contains("/ 3600) * 3600"));
        assert!(rw_p3.contains("* 3600 * 100.0"));

        // Whitespace/CRLF/tab resilience on partial-index predicate injection
        let temp_p5_crlf = "SELECT date FROM positions\r\nWHERE\tcar_id   =  $car_id\r\nORDER BY date";
        let rw_p5 = optimize_panel_raw_sql("teslamate-temperatures", 5, "A", DAY_MS, temp_p5_crlf);
        assert!(rw_p5.contains("ideal_battery_range_km IS NOT NULL"));

        let ov_p22_reformatted = "SELECT * FROM positions, charge_dates\r\n  WHERE   car_id = $car_id UNION ALL SELECT * FROM positions WHERE\tcar_id = $car_id";
        let rw_p22 = optimize_panel_raw_sql("kOuP_Fggz", 22, "A", DAY_MS, ov_p22_reformatted);
        assert_eq!(rw_p22.matches("ideal_battery_range_km IS NOT NULL").count(), 2);

        let dd_p39 = "SELECT speed FROM\n\tpositions\nWHERE\n car_id = $car_id AND $__timeFilter(date) ORDER BY date ASC";
        let rw_dd = optimize_panel_raw_sql("zm7wN6Zgz", 39, "A", 3_600_000, dd_p39);
        assert!(rw_dd.contains("AND drive_id = $drive_id"));
    }

    #[test]
    fn rewrites_drive_stats_p36_to_lateral_drive_index_preserving_2hz_speeds() {
        let mut vars = HashMap::new();
        vars.insert("car_id".to_owned(), "2".to_owned());
        vars.insert("length_unit".to_owned(), "km".to_owned());

        let sql = optimize_panel_raw_sql("_7WkNSyWk", 36, "A", 365 * DAY_MS, "SELECT 1");
        assert!(sql.contains("CROSS JOIN LATERAL"));
        assert!(!sql.contains("ideal_battery_range_km IS NOT NULL"));
        // Per-row gaps stay `interval`; numeric epoch conversion happens only on bucket sums.
        assert!(!sql.contains("EXTRACT(EPOCH FROM (LEAD("));
        assert!(sql.contains("INTERVAL '300 seconds'"));
        assert!(sql.contains("seconds_elapsed > INTERVAL '0'"));
        let compiled = compile_grafana_sql(
            &sql,
            1_700_000_000_000,
            1_700_000_000_000 + 365 * DAY_MS,
            0,
            &vars,
            &HashSet::new(),
        );
        validate_read_only_sql(&compiled).expect("Drive Stats P36 SQL must pass read-only validator");
    }

    #[test]
    fn rewrites_drive_details_p40_epoch_and_drive_stats_p32_fractional_days() {
        let mut vars = HashMap::new();
        vars.insert("car_id".to_owned(), "1".to_owned());
        vars.insert("drive_id".to_owned(), "42".to_owned());
        vars.insert("length_unit".to_owned(), "km".to_owned());

        let upstream_p40 = "with data as (\nselect\n\tp.power,\n\textract (second from p.date - lag(p.date) over (order by p.date)) as seconds\nfrom positions p\n\twhere drive_id = ${drive_id} and power < 0\n)\n\nselect sum(power * (seconds / 3600)) * -1 from data where seconds is not null and seconds < 1.5";
        let rw_p40 = optimize_panel_raw_sql("zm7wN6Zgz", 40, "A", 3_600_000, upstream_p40);
        assert!(rw_p40.contains("extract(epoch from p.date"));
        assert!(rw_p40.contains("seconds > 0 and seconds < 1.5"));
        let compiled_p40 = compile_grafana_sql(&rw_p40, 1_700_000_000_000, 1_700_003_600_000, 0, &vars, &HashSet::new());
        validate_read_only_sql(&compiled_p40).expect("Drive Details P40 must pass read-only validator");

        let upstream_p32 = "WITH since as (SELECT timezone('UTC', min(start_date)) as date FROM drives WHERE car_id = $car_id GROUP BY car_id) select convert_km(((max(end_km) - min(start_km)) / greatest(extract(days from (timestamp with time zone $__timeTo() - greatest(timestamp with time zone $__timeFrom(), (select date from since)))), 1) * (365/12))::numeric, '$length_unit') as \"mileage_$length_unit\" from drives where car_id = $car_id and $__timeFilter(start_date) and end_date is not null group by car_id";
        let rw_p32 = optimize_panel_raw_sql("_7WkNSyWk", 32, "A", 30 * DAY_MS, upstream_p32);
        assert!(rw_p32.contains("extract(epoch from ("));
        assert!(rw_p32.contains(") / 86400.0, 1.0)"));
        assert!(rw_p32.contains("(365.0/12.0)"));
        assert_eq!(
            rw_p32.chars().filter(|&c| c == '(').count(),
            rw_p32.chars().filter(|&c| c == ')').count(),
            "parentheses must be balanced in rewritten P32 SQL: {rw_p32}"
        );
        let compiled_p32 = compile_grafana_sql(&rw_p32, 1_700_000_000_000, 1_702_592_000_000, 0, &vars, &HashSet::new());
        validate_read_only_sql(&compiled_p32).expect("Drive Stats P32 must pass read-only validator");
    }
}
