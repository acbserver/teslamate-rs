//! Chunk-streamed CSV & GPX 1.1 export endpoints extracted from `web.rs`,
//! strictly isolated onto `analytics_pool` with spreadsheet formula-injection neutralization.

use std::borrow::Cow;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use chrono::{DateTime, NaiveDateTime, Utc};
use futures_util::stream;
use tm_db::analytics::{fetch_drive_gpx_page, get_drive_gpx_meta, list_charges};

use crate::actor::AppState;
use crate::web::{
    ChargesQuery, DrivesQuery, db_err, fetch_drives_rows, filter_charge_rows, parse_list_bounds,
};

fn is_csv_formula_trigger(s: &str) -> bool {
    let Some(first) = s.as_bytes().first().copied() else {
        return false;
    };
    match first {
        b'=' | b'+' | b'@' | b'\t' | b'\r' => true,
        b'-' => s[1..].trim().parse::<f64>().is_err(),
        _ => false,
    }
}

/// Neutralizes CSV/Excel formula injection (`=`, `+`, `@`, `\t`, `\r`, or non-numeric `-`)
/// and applies RFC 4180 double-quote escaping.
pub(crate) fn csv_escape(s: &str) -> String {
    let safe: Cow<'_, str> = if is_csv_formula_trigger(s) {
        Cow::Owned(format!("'{s}"))
    } else {
        Cow::Borrowed(s)
    };
    if safe.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe.into_owned()
    }
}

fn fmt_opt_display<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

fn fmt_opt_f64(v: Option<f64>, decimals: usize) -> String {
    v.map(|x| format!("{x:.decimals$}")).unwrap_or_default()
}

pub(crate) async fn drives_export_csv(
    State(state): State<Arc<AppState>>,
    Query(mut q): Query<DrivesQuery>,
) -> Result<Response, (StatusCode, String)> {
    if q.from.as_deref().is_none_or(|s| s.trim().is_empty())
        && q.to.as_deref().is_none_or(|s| s.trim().is_empty())
        && q.range.as_deref().is_none_or(|s| s.trim().is_empty())
    {
        q.range = Some("90d".to_owned());
    }
    let rows = Arc::new(fetch_drives_rows(&state, q).await?);
    const CHUNK_ROWS: usize = 64;
    let body_stream = stream::unfold((rows, 0usize, false), |(rows, idx, sent_hdr)| async move {
        use std::fmt::Write as _;
        if sent_hdr && idx >= rows.len() {
            return None;
        }
        let end = (idx + CHUNK_ROWS).min(rows.len());
        let mut buf = String::with_capacity((end.saturating_sub(idx)) * 140 + 256);
        if !sent_hdr {
            buf.push('\u{FEFF}');
            buf.push_str(
                "drive_id,start_date,duration_min,distance,speed_avg,speed_max,power_max,\
                 start_battery_level,end_battery_level,outside_temp,consumption_kwh,efficiency,\
                 start_address,end_address\r\n",
            );
        }
        for r in &rows[idx..end] {
            let start_s = r
                .start_date
                .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            let _ = writeln!(
                buf,
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{}\r",
                fmt_opt_display(r.drive_id),
                csv_escape(&start_s),
                fmt_opt_display(r.duration_min),
                fmt_opt_display(r.distance),
                fmt_opt_display(r.speed_avg),
                fmt_opt_display(r.speed_max),
                fmt_opt_display(r.power_max),
                fmt_opt_display(r.start_battery_level),
                fmt_opt_display(r.end_battery_level),
                fmt_opt_display(r.outside_temp),
                fmt_opt_f64(r.consumption_kwh, 2),
                fmt_opt_f64(r.efficiency, 3),
                csv_escape(r.start_address.as_deref().unwrap_or("")),
                csv_escape(r.end_address.as_deref().unwrap_or("")),
            );
        }
        Some((Ok::<Bytes, std::io::Error>(Bytes::from(buf)), (rows, end, true)))
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"teslamate-drives.csv\"",
        )
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(body_stream))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

pub(crate) async fn charges_export_csv(
    State(state): State<Arc<AppState>>,
    Query(mut q): Query<ChargesQuery>,
) -> Result<Response, (StatusCode, String)> {
    if q.from.as_deref().is_none_or(|s| s.trim().is_empty())
        && q.to.as_deref().is_none_or(|s| s.trim().is_empty())
        && q.range.as_deref().is_none_or(|s| s.trim().is_empty())
    {
        q.range = Some("90d".to_owned());
    }
    let (from, to) = parse_list_bounds(q.from.as_deref(), q.to.as_deref(), q.range.as_deref());
    let rows = Arc::new(filter_charge_rows(
        list_charges(&state.analytics_pool, q.car_id, from, to)
            .await
            .map_err(db_err)?,
        &q,
    ));

    const CHUNK_ROWS: usize = 64;
    let body_stream = stream::unfold((rows, 0usize, false), |(rows, idx, sent_hdr)| async move {
        use std::fmt::Write as _;
        if sent_hdr && idx >= rows.len() {
            return None;
        }
        let end = (idx + CHUNK_ROWS).min(rows.len());
        let mut buf = String::with_capacity((end.saturating_sub(idx)) * 120 + 256);
        if !sent_hdr {
            buf.push('\u{FEFF}');
            buf.push_str(
                "charge_id,start_date,end_date,duration_min,charger_type,\
                 charge_energy_added_kwh,charge_energy_used_kwh,start_battery_level,\
                 end_battery_level,outside_temp,cost,location\r\n",
            );
        }
        for r in &rows[idx..end] {
            let start_s = r.start_date.format("%Y-%m-%d %H:%M:%S").to_string();
            let end_s = r
                .end_date
                .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            let _ = writeln!(
                buf,
                "{},{},{},{},{},{},{},{},{},{},{},{}\r",
                r.id,
                csv_escape(&start_s),
                csv_escape(&end_s),
                fmt_opt_display(r.duration_min),
                csv_escape(&r.charger_type),
                fmt_opt_display(r.charge_energy_added),
                fmt_opt_display(r.charge_energy_used),
                fmt_opt_display(r.start_battery_level),
                fmt_opt_display(r.end_battery_level),
                fmt_opt_display(r.outside_temp_avg),
                fmt_opt_display(r.cost),
                csv_escape(r.location.as_deref().unwrap_or("")),
            );
        }
        Some((Ok::<Bytes, std::io::Error>(Bytes::from(buf)), (rows, end, true)))
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"teslamate-charges.csv\"",
        )
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(body_stream))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

fn is_valid_wgs84(lat: f64, lon: f64) -> bool {
    lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0
}

fn fmt_gpx_time(ts_ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ts_ms)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
}

const GPX_FOOTER: &str = "    </trkseg>\n  </trk>\n</gpx>\n";

fn write_gpx_header(xml: &mut String, drive_id: i32, first_ts_ms: Option<i64>) {
    use std::fmt::Write as _;

    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str(
        "<gpx version=\"1.1\" creator=\"teslamate-rs\" \
         xmlns=\"http://www.topografix.com/GPX/1/1\" \
         xmlns:tm=\"https://github.com/elvin-li/teslamate-rs/gpx/1\">\n",
    );
    xml.push_str("  <metadata>\n");
    let _ = writeln!(xml, "    <name>Drive #{drive_id}</name>");
    if let Some(first_time) = first_ts_ms.and_then(fmt_gpx_time) {
        let _ = writeln!(xml, "    <time>{first_time}</time>");
    }
    xml.push_str("  </metadata>\n");
    xml.push_str("  <trk>\n");
    let _ = writeln!(xml, "    <name>Drive #{drive_id}</name>");
    xml.push_str("    <trkseg>\n");
}

#[allow(clippy::too_many_arguments)]
fn write_gpx_trkpt(
    xml: &mut String,
    lat: f64,
    lon: f64,
    elev: Option<i16>,
    ts_ms: Option<i64>,
    spd: Option<i16>,
    pwr: Option<i16>,
    soc: Option<i16>,
) {
    use std::fmt::Write as _;

    let _ = writeln!(xml, "      <trkpt lat=\"{lat:.6}\" lon=\"{lon:.6}\">");
    if let Some(ele) = elev {
        let _ = writeln!(xml, "        <ele>{ele}</ele>");
    }
    if let Some(time_str) = ts_ms.and_then(fmt_gpx_time) {
        let _ = writeln!(xml, "        <time>{time_str}</time>");
    }
    if spd.is_some() || pwr.is_some() || soc.is_some() {
        xml.push_str("        <extensions>\n");
        if let Some(v) = spd {
            let _ = writeln!(xml, "          <tm:speed_kmh>{v}</tm:speed_kmh>");
        }
        if let Some(v) = pwr {
            let _ = writeln!(xml, "          <tm:power_kw>{v}</tm:power_kw>");
        }
        if let Some(v) = soc {
            let _ = writeln!(xml, "          <tm:soc>{v}</tm:soc>");
        }
        xml.push_str("        </extensions>\n");
    }
    xml.push_str("      </trkpt>\n");
}

#[cfg(test)]
pub(crate) fn build_drive_gpx_xml(data: &tm_db::analytics::ColumnarDriveTelemetry) -> String {
    let valid_indices: Vec<usize> = (0..data.ts.len())
        .filter(|&i| {
            matches!(
                (data.lat.get(i).copied(), data.lon.get(i).copied()),
                (Some(lat), Some(lon)) if is_valid_wgs84(lat, lon)
            )
        })
        .collect();

    let mut xml = String::with_capacity(valid_indices.len().saturating_mul(160) + 512);
    let first_ts_ms = valid_indices.first().and_then(|&i| data.ts.get(i).copied());
    write_gpx_header(&mut xml, data.drive_id, first_ts_ms);

    for i in valid_indices {
        write_gpx_trkpt(
            &mut xml,
            data.lat[i],
            data.lon[i],
            data.elev.get(i).copied().flatten(),
            data.ts.get(i).copied(),
            data.speed.get(i).copied().flatten(),
            data.power.get(i).copied().flatten(),
            data.soc.get(i).copied().flatten(),
        );
    }

    xml.push_str(GPX_FOOTER);
    xml
}

pub(crate) async fn drive_gpx(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<Response, (StatusCode, String)> {
    const GPX_PAGE_SIZE: i64 = 2000;

    let Some((car_id, start_date, end_date)) =
        get_drive_gpx_meta(&state.analytics_pool, id).await.map_err(db_err)?
    else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("Drive #{id} not found or has no GPS points"),
        ));
    };

    let mut cursor: Option<(NaiveDateTime, i32)> = None;
    let mut first_valid_ts: Option<i64> = None;
    let mut initial_xml = String::new();
    let mut has_more = false;

    loop {
        let page = fetch_drive_gpx_page(
            &state.analytics_pool,
            id,
            car_id,
            start_date,
            end_date,
            cursor,
            GPX_PAGE_SIZE,
        )
        .await
        .map_err(db_err)?;
        if page.is_empty() {
            break;
        }
        let page_full = page.len() as i64 >= GPX_PAGE_SIZE;
        cursor = page.last().map(|p| (p.date, p.id));

        for pt in &page {
            if !is_valid_wgs84(pt.lat, pt.lon) {
                continue;
            }
            if first_valid_ts.is_none() {
                first_valid_ts = Some(pt.ts_ms);
                initial_xml.reserve(page.len().saturating_mul(160) + 512);
                write_gpx_header(&mut initial_xml, id, first_valid_ts);
            }
            write_gpx_trkpt(
                &mut initial_xml,
                pt.lat,
                pt.lon,
                pt.elev,
                Some(pt.ts_ms),
                pt.speed,
                pt.power,
                pt.soc,
            );
        }

        if first_valid_ts.is_some() {
            has_more = page_full;
            break;
        }
        if !page_full {
            break;
        }
    }

    if first_valid_ts.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            format!("Drive #{id} not found or has no GPS points"),
        ));
    }

    if !has_more {
        initial_xml.push_str(GPX_FOOTER);
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/gpx+xml; charset=utf-8")
            .header(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"teslamate-drive-{id}.gpx\""),
            )
            .header(header::CACHE_CONTROL, "private, max-age=300")
            .body(Body::from(initial_xml))
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
    }

    struct GpxStreamState {
        pool: sqlx::PgPool,
        drive_id: i32,
        car_id: i16,
        start_date: NaiveDateTime,
        end_date: Option<NaiveDateTime>,
        cursor: Option<(NaiveDateTime, i32)>,
        phase: u8, // 0 = yield initial, 1 = page DB, 2 = done
    }

    let st = GpxStreamState {
        pool: state.analytics_pool.clone(),
        drive_id: id,
        car_id,
        start_date,
        end_date,
        cursor,
        phase: 0,
    };
    let first_chunk = Some(Bytes::from(initial_xml));
    let byte_stream = stream::unfold((st, first_chunk), |(mut st, mut pending_first)| async move {
        if let Some(bytes) = pending_first.take() {
            st.phase = 1;
            return Some((Ok::<Bytes, std::io::Error>(bytes), (st, None)));
        }
        if st.phase != 1 {
            return None;
        }
        match fetch_drive_gpx_page(
            &st.pool,
            st.drive_id,
            st.car_id,
            st.start_date,
            st.end_date,
            st.cursor,
            GPX_PAGE_SIZE,
        )
        .await
        {
            Ok(page) => {
                if page.is_empty() {
                    st.phase = 2;
                    return Some((Ok(Bytes::from_static(GPX_FOOTER.as_bytes())), (st, None)));
                }
                let page_full = page.len() as i64 >= GPX_PAGE_SIZE;
                st.cursor = page.last().map(|p| (p.date, p.id));
                let mut buf = String::with_capacity(page.len().saturating_mul(160) + 32);
                for pt in &page {
                    if is_valid_wgs84(pt.lat, pt.lon) {
                        write_gpx_trkpt(
                            &mut buf,
                            pt.lat,
                            pt.lon,
                            pt.elev,
                            Some(pt.ts_ms),
                            pt.speed,
                            pt.power,
                            pt.soc,
                        );
                    }
                }
                if !page_full {
                    buf.push_str(GPX_FOOTER);
                    st.phase = 2;
                }
                Some((Ok(Bytes::from(buf)), (st, None)))
            }
            Err(e) => {
                st.phase = 2;
                Some((Err(std::io::Error::other(e.to_string())), (st, None)))
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/gpx+xml; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"teslamate-drive-{id}.gpx\""),
        )
        .header(header::CACHE_CONTROL, "private, max-age=300")
        .body(Body::from_stream(byte_stream))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}
