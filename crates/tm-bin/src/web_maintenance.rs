//! Database maintenance, record repair, and multi-car merge HTTP handlers.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Json;
use serde::Deserialize;

use tm_db::analytics::list_incomplete_records;
use tm_db::maintenance::{
    MaintenanceReport, MergeCarsResult, MergeChargesResult, MergeDrivesResult, delete_charges,
    delete_drives, get_maintenance_report_excluding, merge_cars, merge_charges, merge_drives,
    repair_orphan_charges_excluding, repair_orphan_drives_excluding,
};

use crate::actor::AppState;
use crate::grafana_store::CacheDomain;
use crate::web::{ApiRes, CarIdQuery, db_err};

pub(crate) async fn maintenance_report(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CarIdQuery>,
) -> ApiRes<MaintenanceReport> {
    let (act_d, act_c) = state.active_record_ids().await;
    let rep = get_maintenance_report_excluding(&state.analytics_pool, q.car_id, &act_d, &act_c)
        .await
        .map_err(db_err)?;
    Ok(Json(rep))
}

#[derive(Deserialize)]
pub(crate) struct DriveIdsBody {
    drive_ids: Vec<i32>,
}

pub(crate) async fn maintenance_merge_drives(
    State(state): State<Arc<AppState>>,
    Json(body): Json<DriveIdsBody>,
) -> ApiRes<MergeDrivesResult> {
    let res = merge_drives(&state.pool, &body.drive_ids)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    state.grafana.cache.invalidate_domain(CacheDomain::Drives).await;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub(crate) struct ChargeIdsBody {
    charge_ids: Vec<i32>,
}

pub(crate) async fn maintenance_merge_charges(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ChargeIdsBody>,
) -> ApiRes<MergeChargesResult> {
    let res = merge_charges(&state.pool, &body.charge_ids)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    state.grafana.cache.invalidate_domain(CacheDomain::Charges).await;
    Ok(Json(res))
}

pub(crate) async fn maintenance_delete_drives(
    State(state): State<Arc<AppState>>,
    Json(body): Json<DriveIdsBody>,
) -> ApiRes<serde_json::Value> {
    let deleted = delete_drives(&state.pool, &body.drive_ids)
        .await
        .map_err(db_err)?;
    state.grafana.cache.invalidate_domain(CacheDomain::Drives).await;
    Ok(Json(serde_json::json!({ "deleted": deleted })))
}

pub(crate) async fn maintenance_delete_charges(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ChargeIdsBody>,
) -> ApiRes<serde_json::Value> {
    let deleted = delete_charges(&state.pool, &body.charge_ids)
        .await
        .map_err(db_err)?;
    state.grafana.cache.invalidate_domain(CacheDomain::Charges).await;
    Ok(Json(serde_json::json!({ "deleted": deleted })))
}

pub(crate) async fn maintenance_repair_orphan_drives(
    State(state): State<Arc<AppState>>,
    Json(body): Json<DriveIdsBody>,
) -> ApiRes<serde_json::Value> {
    let (act_d, _) = state.active_record_ids().await;
    let (closed, deleted, skipped) =
        repair_orphan_drives_excluding(&state.pool, &body.drive_ids, &act_d)
            .await
            .map_err(db_err)?;
    state.grafana.cache.invalidate_domain(CacheDomain::Drives).await;
    Ok(Json(
        serde_json::json!({ "closed": closed, "deleted": deleted, "skipped": skipped }),
    ))
}

pub(crate) async fn maintenance_repair_orphan_charges(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ChargeIdsBody>,
) -> ApiRes<serde_json::Value> {
    let (_, act_c) = state.active_record_ids().await;
    let (completed, deleted, skipped) =
        repair_orphan_charges_excluding(&state.pool, &body.charge_ids, &act_c)
            .await
            .map_err(db_err)?;
    state.grafana.cache.invalidate_domain(CacheDomain::Charges).await;
    Ok(Json(
        serde_json::json!({ "completed": completed, "deleted": deleted, "skipped": skipped }),
    ))
}

#[derive(Deserialize)]
pub(crate) struct MergeCarsBody {
    source_car_id: i16,
    target_car_id: i16,
    #[serde(default = "default_true")]
    delete_source: bool,
}

fn default_true() -> bool {
    true
}

pub(crate) async fn maintenance_merge_cars(
    State(state): State<Arc<AppState>>,
    Json(body): Json<MergeCarsBody>,
) -> ApiRes<MergeCarsResult> {
    let res = merge_cars(
        &state.pool,
        body.source_car_id,
        body.target_car_id,
        body.delete_source,
    )
    .await
    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    state.grafana.cache.clear().await;
    state.reconcile_vehicles(false).await;
    Ok(Json(res))
}

pub(crate) async fn incomplete_records(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CarIdQuery>,
) -> ApiRes<serde_json::Value> {
    let (drives, charges) = list_incomplete_records(&state.analytics_pool, q.car_id)
        .await
        .map_err(db_err)?;
    Ok(Json(
        serde_json::json!({ "drives": drives, "charges": charges }),
    ))
}
