use chrono::{DateTime, NaiveDateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use tracing::warn;

use tm_core::units::miles_to_km;
use tm_core::{
    ChargeSnapshot, DriveSnapshot, InputEvent, StreamSnapshot, VehicleDataSnapshot, VehicleState,
};
use tm_crypto_api::ApiError;
use tm_crypto_api::owner_api::{ApiVehicle, DriveState as ApiDriveState};
use tm_db::NewPosition;
use tm_db::types::NewCharge;
use tm_io::SrtmReader;

pub(crate) fn map_api_err(err: ApiError) -> InputEvent {
    match err {
        ApiError::TooManyRequests(sec) => InputEvent::ApiError {
            retry_after_sec: Some(sec),
            in_service: false,
            unauthorized: false,
        },
        ApiError::VehicleInService => InputEvent::ApiError {
            retry_after_sec: None,
            in_service: true,
            unauthorized: false,
        },
        ApiError::Unauthorized => InputEvent::ApiError {
            retry_after_sec: None,
            in_service: false,
            unauthorized: true,
        },
        _ => InputEvent::ApiError {
            retry_after_sec: None,
            in_service: false,
            unauthorized: false,
        },
    }
}

pub(crate) fn ts_ms_to_naive(ts_ms: Option<i64>) -> NaiveDateTime {
    ts_ms
        .and_then(DateTime::from_timestamp_millis)
        .unwrap_or_else(Utc::now)
        .naive_utc()
}

pub(crate) fn to_dec(val: Option<f64>, scale: u32) -> Option<Decimal> {
    val.and_then(|v| {
        v.is_finite()
            .then(|| Decimal::from_f64(v).map(|d| d.round_dp(scale)))
            .flatten()
    })
}

pub(crate) fn is_valid_coord(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && lat.abs() <= 90.0
        && lon.abs() <= 180.0
        && !(lat.abs() < 1e-6 && lon.abs() < 1e-6)
}

pub(crate) fn build_position_with_elevation(
    car_id: i16,
    drive_id: Option<i32>,
    lat: Option<f64>,
    lon: Option<f64>,
    date: NaiveDateTime,
    d: &VehicleDataSnapshot,
    elevation: Option<i16>,
) -> Option<NewPosition> {
    let lat = lat?;
    let lon = lon?;
    if !is_valid_coord(lat, lon) {
        return None;
    }
    Some(NewPosition {
        date,
        latitude: to_dec(Some(lat), 6)?,
        longitude: to_dec(Some(lon), 6)?,
        speed: d.drive.speed_kmh,
        power: d.drive.power_kw,
        odometer: d.odometer_km,
        ideal_battery_range_km: to_dec(d.charge.ideal_battery_range_km, 2),
        battery_level: d.charge.battery_level,
        outside_temp: to_dec(d.outside_temp, 1),
        elevation,
        fan_status: d.fan_status,
        driver_temp_setting: to_dec(d.driver_temp_setting, 1),
        passenger_temp_setting: to_dec(d.passenger_temp_setting, 1),
        is_climate_on: d.is_climate_on,
        is_rear_defroster_on: d.is_rear_defroster_on,
        is_front_defroster_on: d.is_front_defroster_on,
        car_id,
        drive_id,
        inside_temp: to_dec(d.inside_temp, 1),
        battery_heater: d.battery_heater,
        battery_heater_on: d.charge.battery_heater_on,
        battery_heater_no_power: d.battery_heater_no_power,
        est_battery_range_km: to_dec(d.charge.est_battery_range_km, 2),
        rated_battery_range_km: to_dec(d.charge.rated_battery_range_km, 2),
        usable_battery_level: d.charge.usable_battery_level,
        tpms_pressure_fl: to_dec(d.tpms_pressure_fl, 1),
        tpms_pressure_fr: to_dec(d.tpms_pressure_fr, 1),
        tpms_pressure_rl: to_dec(d.tpms_pressure_rl, 1),
        tpms_pressure_rr: to_dec(d.tpms_pressure_rr, 1),
    })
}

pub(crate) async fn build_position_at(
    car_id: i16,
    drive_id: Option<i32>,
    lat: Option<f64>,
    lon: Option<f64>,
    date: NaiveDateTime,
    d: &VehicleDataSnapshot,
    srtm: Option<&SrtmReader>,
) -> Option<NewPosition> {
    let lat_v = lat?;
    let lon_v = lon?;
    if !is_valid_coord(lat_v, lon_v) {
        return None;
    }
    let elevation = match srtm {
        Some(s) => s.elevation_async(lat_v, lon_v).await,
        None => None,
    };
    build_position_with_elevation(car_id, drive_id, Some(lat_v), Some(lon_v), date, d, elevation)
}

pub(crate) fn should_use_srtm(use_streaming_api: bool, state: &VehicleState) -> bool {
    if !use_streaming_api || !state.is_stream_reliable() {
        return true;
    }
    let now_ms = Utc::now().timestamp_millis();
    !state
        .last_stream_ts_ms
        .is_some_and(|ts| now_ms.saturating_sub(ts) < 60_000)
}

pub(crate) async fn build_position(
    car_id: i16,
    drive_id: Option<i32>,
    snap_opt: Option<&VehicleDataSnapshot>,
    srtm: &SrtmReader,
    use_srtm: bool,
) -> Option<NewPosition> {
    let d = snap_opt?;
    let date = ts_ms_to_naive(d.drive.timestamp_ms.or(d.timestamp_ms));
    build_position_at(
        car_id,
        drive_id,
        d.drive.latitude,
        d.drive.longitude,
        date,
        d,
        use_srtm.then_some(srtm),
    )
    .await
}

pub(crate) fn build_stream_position(
    car_id: i16,
    drive_id: Option<i32>,
    f: &StreamSnapshot,
) -> Option<NewPosition> {
    let lat_f = f.latitude?;
    let lon_f = f.longitude?;
    if !is_valid_coord(lat_f, lon_f) {
        return None;
    }
    let lat = to_dec(Some(lat_f), 6)?;
    let lon = to_dec(Some(lon_f), 6)?;
    Some(NewPosition {
        date: ts_ms_to_naive(Some(f.timestamp_ms)),
        latitude: lat,
        longitude: lon,
        speed: f.speed_kmh,
        power: f.power_kw,
        odometer: f.odometer_km,
        ideal_battery_range_km: None,
        battery_level: f.soc,
        outside_temp: None,
        elevation: f.elevation_m,
        fan_status: None,
        driver_temp_setting: None,
        passenger_temp_setting: None,
        is_climate_on: None,
        is_rear_defroster_on: None,
        is_front_defroster_on: None,
        car_id,
        drive_id,
        inside_temp: None,
        battery_heater: None,
        battery_heater_on: None,
        battery_heater_no_power: None,
        est_battery_range_km: None,
        rated_battery_range_km: None,
        usable_battery_level: None,
        tpms_pressure_fl: None,
        tpms_pressure_fr: None,
        tpms_pressure_rl: None,
        tpms_pressure_rr: None,
    })
}

pub(crate) fn build_charge(d: &VehicleDataSnapshot) -> Option<NewCharge> {
    let added = to_dec(d.charge.charge_energy_added.or(Some(0.0)), 2)?;
    let ideal = to_dec(d.charge.ideal_battery_range_km.or(Some(0.0)), 2)?;
    Some(NewCharge {
        date: ts_ms_to_naive(d.charge.timestamp_ms.or(d.timestamp_ms)),
        battery_heater_on: d.charge.battery_heater_on,
        battery_level: d.charge.battery_level,
        usable_battery_level: d.charge.usable_battery_level,
        charge_energy_added: added,
        charger_actual_current: d.charge.charger_actual_current,
        charger_phases: d.charge.charger_phases,
        charger_pilot_current: d.charge.charger_pilot_current,
        charger_power: d.charge.charger_power.unwrap_or(0),
        charger_voltage: d.charge.charger_voltage,
        fast_charger_present: d.charge.fast_charger_present,
        conn_charge_cable: d.charge.conn_charge_cable.clone(),
        fast_charger_brand: d.charge.fast_charger_brand.clone(),
        fast_charger_type: d.charge.fast_charger_type.clone(),
        ideal_battery_range_km: ideal,
        rated_battery_range_km: to_dec(d.charge.rated_battery_range_km, 2),
        not_enough_power_to_heat: d.charge.not_enough_power_to_heat,
        outside_temp: to_dec(d.outside_temp, 1),
        battery_heater: d.battery_heater,
        battery_heater_no_power: d.battery_heater_no_power,
    })
}

fn out_of_china(lat: f64, lon: f64) -> bool {
    !(72.004..=137.8347).contains(&lon) || !(0.8293..=55.8271).contains(&lat)
}

fn transform_gcj_lat(x: f64, y: f64) -> f64 {
    let pi = std::f64::consts::PI;
    let mut ret = -100.0 + 2.0 * x + 3.0 * y + 0.2 * y * y + 0.1 * x * y + 0.2 * x.abs().sqrt();
    ret += (20.0 * (6.0 * x * pi).sin() + 20.0 * (2.0 * x * pi).sin()) * 2.0 / 3.0;
    ret += (20.0 * (y * pi).sin() + 40.0 * (y / 3.0 * pi).sin()) * 2.0 / 3.0;
    ret += (160.0 * (y / 12.0 * pi).sin() + 320.0 * (y * pi / 30.0).sin()) * 2.0 / 3.0;
    ret
}

fn transform_gcj_lon(x: f64, y: f64) -> f64 {
    let pi = std::f64::consts::PI;
    let mut ret = 300.0 + x + 2.0 * y + 0.1 * x * x + 0.1 * x * y + 0.1 * x.abs().sqrt();
    ret += (20.0 * (6.0 * x * pi).sin() + 20.0 * (2.0 * x * pi).sin()) * 2.0 / 3.0;
    ret += (20.0 * (x * pi).sin() + 40.0 * (x / 3.0 * pi).sin()) * 2.0 / 3.0;
    ret += (150.0 * (x / 12.0 * pi).sin() + 300.0 * (x / 30.0 * pi).sin()) * 2.0 / 3.0;
    ret
}

pub(crate) fn wgs84_to_gcj02(lat: f64, lon: f64) -> (f64, f64) {
    if out_of_china(lat, lon) {
        return (lat, lon);
    }
    const A: f64 = 6378245.0;
    const EE: f64 = 0.006_693_421_622_965_943;
    let pi = std::f64::consts::PI;
    let d_lat = transform_gcj_lat(lon - 105.0, lat - 35.0);
    let d_lon = transform_gcj_lon(lon - 105.0, lat - 35.0);
    let rad_lat = lat / 180.0 * pi;
    let mut magic = rad_lat.sin();
    magic = 1.0 - EE * magic * magic;
    let sqrt_magic = magic.sqrt();
    let d_lat_deg = (d_lat * 180.0) / (((A * (1.0 - EE)) / (magic * sqrt_magic)) * pi);
    let d_lon_deg = (d_lon * 180.0) / ((A / sqrt_magic) * rad_lat.cos() * pi);
    (lat + d_lat_deg, lon + d_lon_deg)
}

pub(crate) fn gcj02_to_wgs84(lat: f64, lon: f64) -> (f64, f64) {
    if out_of_china(lat, lon) {
        return (lat, lon);
    }
    let mut wlat = lat;
    let mut wlon = lon;
    for _ in 0..4 {
        let (glat, glon) = wgs84_to_gcj02(wlat, wlon);
        wlat += lat - glat;
        wlon += lon - glon;
    }
    (wlat, wlon)
}

/// Resolves WGS-84 drive coordinates, preferring `latitude`/`longitude` and falling back
/// to `native_latitude`/`native_longitude` (converting GCJ-02 to WGS-84 when needed).
pub(crate) fn resolve_drive_coords(d: &ApiDriveState) -> (Option<f64>, Option<f64>) {
    if let (Some(lat), Some(lon)) = (d.latitude, d.longitude) {
        return (Some(lat), Some(lon));
    }
    if let (Some(nlat), Some(nlon)) = (d.native_latitude, d.native_longitude) {
        match d.native_type.as_deref() {
            Some("wgs") | None => return (Some(nlat), Some(nlon)),
            Some("gcj") => {
                let (wlat, wlon) = gcj02_to_wgs84(nlat, nlon);
                return (Some(wlat), Some(wlon));
            }
            other => {
                warn!(native_type = ?other, "unsupported native_type without latitude/longitude");
                return (None, None);
            }
        }
    }
    (None, None)
}

pub(crate) fn api_vehicle_to_snapshot(v: &ApiVehicle) -> VehicleDataSnapshot {
    let ds = v.drive_state.as_ref();
    let cs = v.charge_state.as_ref();
    let cl = v.climate_state.as_ref();
    let vs = v.vehicle_state.as_ref();
    let (drive_lat, drive_lon) = ds.map_or((None, None), resolve_drive_coords);

    let doors_open = vs.is_some_and(|s| {
        s.df.unwrap_or(0) > 0
            || s.dr.unwrap_or(0) > 0
            || s.pf.unwrap_or(0) > 0
            || s.pr.unwrap_or(0) > 0
    });
    let windows_open = vs.is_some_and(|s| {
        s.fd_window.unwrap_or(0) > 0
            || s.rd_window.unwrap_or(0) > 0
            || s.fp_window.unwrap_or(0) > 0
            || s.rp_window.unwrap_or(0) > 0
    });

    VehicleDataSnapshot {
        display_name: vs
            .and_then(|s| s.vehicle_name.clone())
            .filter(|n| !n.is_empty())
            .or_else(|| v.display_name.clone()),
        timestamp_ms: ds.and_then(|d| d.timestamp).or_else(|| vs.and_then(|s| s.timestamp)),
        odometer_km: vs.and_then(|s| s.odometer).map(miles_to_km),
        outside_temp: cl.and_then(|c| c.outside_temp),
        inside_temp: cl.and_then(|c| c.inside_temp),
        is_climate_on: cl.and_then(|c| c.is_climate_on),
        is_preconditioning: cl.and_then(|c| c.is_preconditioning),
        is_rear_defroster_on: cl.and_then(|c| c.is_rear_defroster_on),
        is_front_defroster_on: cl.and_then(|c| c.is_front_defroster_on),
        fan_status: cl.and_then(|c| c.fan_status),
        driver_temp_setting: cl.and_then(|c| c.driver_temp_setting),
        passenger_temp_setting: cl.and_then(|c| c.passenger_temp_setting),
        battery_heater: cl.and_then(|c| c.battery_heater),
        battery_heater_no_power: cl.and_then(|c| c.battery_heater_no_power),
        climate_keeper_mode: cl.and_then(|c| c.climate_keeper_mode.clone()),
        locked: vs.and_then(|s| s.locked),
        sentry_mode: vs.and_then(|s| s.sentry_mode),
        is_user_present: vs.and_then(|s| s.is_user_present),
        doors_open,
        trunk_open: vs.is_some_and(|s| s.rt.unwrap_or(0) > 0),
        frunk_open: vs.is_some_and(|s| s.ft.unwrap_or(0) > 0),
        windows_open,
        driver_front_door_open: vs.and_then(|s| s.df.map(|x| x > 0)),
        driver_rear_door_open: vs.and_then(|s| s.dr.map(|x| x > 0)),
        passenger_front_door_open: vs.and_then(|s| s.pf.map(|x| x > 0)),
        passenger_rear_door_open: vs.and_then(|s| s.pr.map(|x| x > 0)),
        driver_front_window_open: vs.and_then(|s| s.fd_window.map(|x| x > 0)),
        driver_rear_window_open: vs.and_then(|s| s.rd_window.map(|x| x > 0)),
        passenger_front_window_open: vs.and_then(|s| s.fp_window.map(|x| x > 0)),
        passenger_rear_window_open: vs.and_then(|s| s.rp_window.map(|x| x > 0)),
        service_mode: vs.and_then(|s| s.service_mode),
        center_display_state: vs.and_then(|s| s.center_display_state),
        car_version: vs.and_then(|s| s.car_version.clone()),
        update_status: vs.and_then(|s| s.software_update.as_ref().and_then(|u| u.status.clone())),
        update_version: vs.and_then(|s| s.software_update.as_ref().and_then(|u| u.version.clone())),
        download_perc: vs.and_then(|s| s.software_update.as_ref().and_then(|u| u.download_perc)),
        install_perc: vs.and_then(|s| s.software_update.as_ref().and_then(|u| u.install_perc)),
        tpms_pressure_fl: vs.and_then(|s| s.tpms_pressure_fl),
        tpms_pressure_fr: vs.and_then(|s| s.tpms_pressure_fr),
        tpms_pressure_rl: vs.and_then(|s| s.tpms_pressure_rl),
        tpms_pressure_rr: vs.and_then(|s| s.tpms_pressure_rr),
        tpms_soft_warning_fl: vs.and_then(|s| s.tpms_soft_warning_fl),
        tpms_soft_warning_fr: vs.and_then(|s| s.tpms_soft_warning_fr),
        tpms_soft_warning_rl: vs.and_then(|s| s.tpms_soft_warning_rl),
        tpms_soft_warning_rr: vs.and_then(|s| s.tpms_soft_warning_rr),
        drive: DriveSnapshot {
            timestamp_ms: ds.and_then(|d| d.timestamp),
            latitude: drive_lat,
            longitude: drive_lon,
            speed_kmh: ds
                .and_then(|d| d.speed)
                .filter(|m| m.is_finite())
                .map(|m| miles_to_km(m).round().clamp(i16::MIN as f64, i16::MAX as f64) as i16),
            power_kw: ds
                .and_then(|d| d.power)
                .filter(|p| p.is_finite())
                .map(|p| p.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16),
            heading: ds.and_then(|d| d.heading),
            shift_state: ds.and_then(|d| d.shift_state.clone()),
            active_route_destination: ds.and_then(|d| d.active_route_destination.clone()),
            active_route_latitude: ds.and_then(|d| d.active_route_latitude),
            active_route_longitude: ds.and_then(|d| d.active_route_longitude),
            active_route_energy_at_arrival: ds.and_then(|d| d.active_route_energy_at_arrival),
            active_route_miles_to_arrival: ds.and_then(|d| d.active_route_miles_to_arrival),
            active_route_minutes_to_arrival: ds.and_then(|d| d.active_route_minutes_to_arrival),
            active_route_traffic_minutes_delay: ds.and_then(|d| d.active_route_traffic_minutes_delay),
        },
        charge: ChargeSnapshot {
            timestamp_ms: cs.and_then(|c| c.timestamp),
            charging_state: cs.and_then(|c| c.charging_state.clone()),
            battery_level: cs.and_then(|c| c.battery_level),
            usable_battery_level: cs.and_then(|c| c.usable_battery_level),
            ideal_battery_range_km: cs.and_then(|c| c.ideal_battery_range).map(miles_to_km),
            est_battery_range_km: cs.and_then(|c| c.est_battery_range).map(miles_to_km),
            rated_battery_range_km: cs.and_then(|c| c.battery_range).map(miles_to_km),
            charge_energy_added: cs.and_then(|c| c.charge_energy_added),
            charger_power: cs
                .and_then(|c| c.charger_power)
                .filter(|p| p.is_finite())
                .map(|p| p.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16),
            charger_actual_current: cs.and_then(|c| c.charger_actual_current),
            charger_phases: cs.and_then(|c| c.charger_phases),
            charger_pilot_current: cs.and_then(|c| c.charger_pilot_current),
            charger_voltage: cs.and_then(|c| c.charger_voltage),
            fast_charger_present: cs.and_then(|c| c.fast_charger_present),
            conn_charge_cable: cs.and_then(|c| c.conn_charge_cable.clone()),
            fast_charger_brand: cs.and_then(|c| c.fast_charger_brand.clone()),
            fast_charger_type: cs.and_then(|c| c.fast_charger_type.clone()),
            not_enough_power_to_heat: cs.and_then(|c| c.not_enough_power_to_heat),
            battery_heater_on: cs.and_then(|c| c.battery_heater_on),
            charge_port_door_open: cs.and_then(|c| c.charge_port_door_open),
            charge_limit_soc: cs.and_then(|c| c.charge_limit_soc),
            charge_current_request: cs.and_then(|c| c.charge_current_request),
            charge_current_request_max: cs.and_then(|c| c.charge_current_request_max),
            scheduled_charging_start_time: cs.and_then(|c| c.scheduled_charging_start_time),
            time_to_full_charge: cs.and_then(|c| c.time_to_full_charge),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_drive_coords_prefers_wgs_and_converts_gcj() {
        let mut ds = ApiDriveState {
            latitude: Some(31.2304),
            longitude: Some(121.4737),
            native_latitude: Some(31.2276),
            native_longitude: Some(121.4785),
            native_type: Some("gcj".to_owned()),
            ..Default::default()
        };
        assert_eq!(resolve_drive_coords(&ds), (Some(31.2304), Some(121.4737)));

        ds.latitude = None;
        ds.longitude = None;
        ds.native_type = Some("wgs".to_owned());
        assert_eq!(resolve_drive_coords(&ds), (Some(31.2276), Some(121.4785)));

        ds.native_type = Some("gcj".to_owned());
        let (glat, glon) = wgs84_to_gcj02(31.2304, 121.4737);
        ds.native_latitude = Some(glat);
        ds.native_longitude = Some(glon);
        let (wlat, wlon) = resolve_drive_coords(&ds);
        assert!((wlat.unwrap() - 31.2304).abs() < 1e-5);
        assert!((wlon.unwrap() - 121.4737).abs() < 1e-5);
    }

    #[test]
    fn should_use_srtm_falls_back_when_stream_silent() {
        let mut st = VehicleState::new(0);
        assert!(should_use_srtm(false, &st));
        assert!(should_use_srtm(true, &st));

        st.stream_connected = true;
        assert!(should_use_srtm(true, &st));

        let now_ms = Utc::now().timestamp_millis();
        st.last_stream_ts_ms = Some(now_ms - 120_000);
        assert!(should_use_srtm(true, &st));

        st.last_stream_ts_ms = Some(now_ms - 5_000);
        assert!(!should_use_srtm(true, &st));
    }

    #[test]
    fn stream_position_never_sets_ideal_battery_range_and_rejects_null_island() {
        let mut frame = StreamSnapshot {
            timestamp_ms: 1_700_000_000_000,
            latitude: Some(0.0),
            longitude: Some(0.0),
            speed_kmh: Some(80),
            power_kw: Some(15),
            odometer_km: Some(12345.6),
            soc: Some(75),
            elevation_m: Some(42),
            heading: Some(180),
            shift_state: Some("D".to_owned()),
            rated_range_km: Some(350.0),
            est_range_km: Some(340.0),
        };
        assert!(build_stream_position(1, Some(10), &frame).is_none());

        frame.latitude = Some(33.6846);
        frame.longitude = Some(-117.8265);
        let pos = build_stream_position(1, Some(10), &frame).expect("valid stream coord");
        assert!(pos.ideal_battery_range_km.is_none());
        assert_eq!(pos.drive_id, Some(10));
        assert_eq!(pos.elevation, Some(42));
    }

    #[test]
    fn api_vehicle_to_snapshot_rejects_non_finite_speed_and_power() {
        let mut v: ApiVehicle = serde_json::from_str(r#"{"id":1,"vehicle_id":2,"vin":"5YJ3"}"#).unwrap();
        let mut ds: ApiDriveState = serde_json::from_str("{}").unwrap();
        ds.speed = Some(f64::NAN);
        ds.power = Some(f64::INFINITY);
        v.drive_state = Some(ds);
        let snap = api_vehicle_to_snapshot(&v);
        assert_eq!(snap.drive.speed_kmh, None);
        assert_eq!(snap.drive.power_kw, None);
    }
}
