//! Multi-account Tesla OAuth Vault management and vehicle-account binding handlers.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Json;
use serde::{Deserialize, Serialize};

use tm_crypto_api::oauth::token_region;
use tm_db::accounts::{
    create_account, delete_account, get_account, list_accounts_conn,
    list_car_account_bindings_conn, set_car_account_override, update_account,
};
use tm_db::queries::list_cars_with_settings_conn;

use crate::actor::AppState;
use crate::web::{ApiRes, db_err};

#[derive(Serialize)]
pub(crate) struct AccountCarLink {
    pub(crate) car_id: i16,
    pub(crate) car_name: Option<String>,
    pub(crate) vin: Option<String>,
    pub(crate) remote_eid: i64,
    pub(crate) manual_override: bool,
    pub(crate) active: bool,
    pub(crate) last_seen_at: String,
}

#[derive(Serialize)]
pub(crate) struct AccountSummary {
    pub(crate) id: i32,
    pub(crate) label: String,
    pub(crate) region: String,
    pub(crate) enabled: bool,
    pub(crate) is_primary: bool,
    pub(crate) has_tokens: bool,
    pub(crate) access_expires_unix: Option<i64>,
    pub(crate) last_synced_at: Option<String>,
    pub(crate) last_error: Option<String>,
    pub(crate) updated_at: String,
    pub(crate) cars: Vec<AccountCarLink>,
}

pub(crate) fn assemble_account_summaries(
    state: &AppState,
    accounts: Vec<tm_db::types::AccountRow>,
    bindings: &[tm_db::types::CarAccountRow],
    cars: &[tm_db::types::CarWithSettings],
    active_map: &HashMap<i16, crate::actor::CarBinding>,
) -> (Vec<AccountSummary>, Option<i64>) {
    let car_info: HashMap<i16, (Option<String>, Option<String>)> = cars
        .iter()
        .map(|c| (c.car.id, (c.car.name.clone(), Some(c.car.vin.clone()))))
        .collect();

    let mut out = Vec::with_capacity(accounts.len());
    let mut primary_exp_unix: Option<i64> = None;
    for (idx, acc) in accounts.into_iter().enumerate() {
        let dec = state.decrypt_account_row(&acc);
        let exp_unix = dec.and_then(|p| p.exp_unix);
        if idx == 0 {
            primary_exp_unix = exp_unix;
        }
        let cars_for_acc = bindings
            .iter()
            .filter(|b| b.account_id == acc.id)
            .map(|b| {
                let (car_name, vin) = car_info.get(&b.car_id).cloned().unwrap_or((None, None));
                AccountCarLink {
                    car_id: b.car_id,
                    car_name,
                    vin,
                    remote_eid: b.remote_eid,
                    manual_override: b.manual_override,
                    active: active_map
                        .get(&b.car_id)
                        .is_some_and(|ab| ab.account_id == acc.id),
                    last_seen_at: format!("{}Z", b.last_seen_at.format("%Y-%m-%dT%H:%M:%S")),
                }
            })
            .collect();
        out.push(AccountSummary {
            id: acc.id,
            label: acc.label,
            region: acc.region,
            enabled: acc.enabled,
            is_primary: acc.is_primary,
            has_tokens: acc.refresh.is_some(),
            access_expires_unix: exp_unix,
            last_synced_at: acc
                .last_synced_at
                .map(|t| format!("{}Z", t.format("%Y-%m-%dT%H:%M:%S"))),
            last_error: acc.last_error,
            updated_at: acc.updated_at.to_string(),
            cars: cars_for_acc,
        });
    }
    (out, primary_exp_unix)
}

pub(crate) async fn build_account_summaries(state: &AppState) -> Vec<AccountSummary> {
    let (accounts, bindings, cars) = match state.analytics_pool.acquire().await {
        Ok(mut conn) => (
            list_accounts_conn(&mut conn).await.unwrap_or_default(),
            list_car_account_bindings_conn(&mut conn)
                .await
                .unwrap_or_default(),
            list_cars_with_settings_conn(&mut conn)
                .await
                .unwrap_or_default(),
        ),
        Err(_) => (Vec::new(), Vec::new(), Vec::new()),
    };
    let active_map = state.car_bindings.read().await.clone();
    assemble_account_summaries(state, accounts, &bindings, &cars, &active_map).0
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
pub(crate) struct CreateAccountBody {
    label: Option<String>,
    region: Option<String>,
    access_token: String,
    refresh_token: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    is_primary: bool,
}

#[derive(Deserialize)]
pub(crate) struct UpdateAccountBody {
    label: Option<String>,
    region: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    enabled: Option<bool>,
    is_primary: Option<bool>,
}

#[derive(Deserialize)]
pub(crate) struct CarAccountBody {
    account_id: Option<i32>,
}

fn normalize_region_input(region: Option<&str>, access: &str, refresh: &str) -> String {
    match region.map(str::trim).filter(|s| !s.is_empty() && *s != "auto") {
        Some("cn") => "cn".to_owned(),
        Some("global") => "global".to_owned(),
        _ => token_region(access, refresh).to_owned(),
    }
}

pub(crate) async fn accounts_list(
    State(state): State<Arc<AppState>>,
) -> ApiRes<Vec<AccountSummary>> {
    Ok(Json(build_account_summaries(&state).await))
}

pub(crate) async fn accounts_create(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateAccountBody>,
) -> ApiRes<AccountSummary> {
    let vault = state.vault.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "ENCRYPTION_KEY is not configured".to_owned(),
    ))?;
    let acc_tok = body.access_token.trim();
    let ref_tok = body.refresh_token.trim();
    if ref_tok.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "refresh_token is required".to_owned(),
        ));
    }
    let region = normalize_region_input(body.region.as_deref(), acc_tok, ref_tok);
    let label = body
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Account")
        .to_owned();
    let enc_acc = vault.encrypt(acc_tok).map_err(db_err)?;
    let enc_ref = vault.encrypt(ref_tok).map_err(db_err)?;

    let created = create_account(
        &state.pool,
        &label,
        &region,
        &enc_acc,
        &enc_ref,
        body.enabled,
        body.is_primary,
    )
    .await
    .map_err(db_err)?;

    state.invalidate_account_cache(created.id).await;
    state.reconcile_vehicles(true).await;

    build_account_summaries(&state)
        .await
        .into_iter()
        .find(|a| a.id == created.id)
        .ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "created account missing".to_owned(),
        ))
        .map(Json)
}

pub(crate) async fn accounts_update(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Json(body): Json<UpdateAccountBody>,
) -> ApiRes<AccountSummary> {
    let clean_label = body.label.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let acct_lock = state.lock_for_account(id).await;
    {
        let _guard = acct_lock.lock().await;
        let existing = get_account(&state.pool, id)
            .await
            .map_err(db_err)?
            .ok_or((StatusCode::NOT_FOUND, format!("account {id} not found")))?;

        let (enc_acc, enc_ref, computed_region) =
            if body.access_token.is_some() || body.refresh_token.is_some() {
                let vault = state.vault.as_ref().ok_or((
                    StatusCode::BAD_REQUEST,
                    "ENCRYPTION_KEY is not configured".to_owned(),
                ))?;
                if body
                    .refresh_token
                    .as_deref()
                    .is_some_and(|s| s.trim().is_empty())
                {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "refresh_token cannot be empty".to_owned(),
                    ));
                }
                let req_acc = body
                    .access_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let req_ref = body
                    .refresh_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let cur_dec = if req_acc.is_none() || req_ref.is_none() {
                    state.decrypt_account_tokens(id).await
                } else {
                    None
                };
                let new_acc = match req_acc {
                    Some(v) => v,
                    None => cur_dec
                        .as_ref()
                        .map(|c| c.access.clone())
                        .filter(|s| !s.is_empty())
                        .ok_or((
                            StatusCode::BAD_REQUEST,
                            "existing access_token unavailable; provide access_token explicitly"
                                .to_owned(),
                        ))?,
                };
                let new_ref = match req_ref {
                    Some(v) => v,
                    None => cur_dec
                        .as_ref()
                        .map(|c| c.refresh.clone())
                        .filter(|s| !s.is_empty())
                        .ok_or((
                            StatusCode::BAD_REQUEST,
                            "existing refresh_token unavailable; provide refresh_token explicitly"
                                .to_owned(),
                        ))?,
                };
                let reg = normalize_region_input(
                    body.region.as_deref().or(Some(existing.region.as_str())),
                    &new_acc,
                    &new_ref,
                );
                let ea = vault.encrypt(&new_acc).map_err(db_err)?;
                let er = vault.encrypt(&new_ref).map_err(db_err)?;
                (Some(ea), Some(er), Some(reg))
            } else {
                let reg = body.region.as_deref().map(|r| match r.trim() {
                    "cn" => "cn".to_owned(),
                    "global" => "global".to_owned(),
                    _ => existing.region.clone(),
                });
                (None, None, reg)
            };

        update_account(
            &state.pool,
            id,
            clean_label,
            computed_region.as_deref(),
            enc_acc.as_deref(),
            enc_ref.as_deref(),
            body.enabled,
            body.is_primary,
        )
        .await
        .map_err(db_err)?
        .ok_or((StatusCode::NOT_FOUND, format!("account {id} not found")))?;

        state.invalidate_account_cache(id).await;
        if body.access_token.is_some() || body.refresh_token.is_some() {
            state.remove_emergency_journal(id);
        }
    }
    let needs_sync = body.access_token.is_some()
        || body.refresh_token.is_some()
        || body.enabled == Some(true);
    state.reconcile_vehicles(needs_sync).await;

    build_account_summaries(&state)
        .await
        .into_iter()
        .find(|a| a.id == id)
        .ok_or((StatusCode::NOT_FOUND, format!("account {id} not found")))
        .map(Json)
}

pub(crate) async fn accounts_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> ApiRes<Vec<AccountSummary>> {
    let acct_lock = state.lock_for_account(id).await;
    {
        let _guard = acct_lock.lock().await;
        let deleted = delete_account(&state.pool, id).await.map_err(db_err)?;
        if !deleted {
            return Err((StatusCode::NOT_FOUND, format!("account {id} not found")));
        }
        state.invalidate_account_cache(id).await;
        state.remove_emergency_journal(id);
    }
    drop(acct_lock);
    state.account_locks.lock().await.remove(&id);
    state.reconcile_vehicles(false).await;
    Ok(Json(build_account_summaries(&state).await))
}

pub(crate) async fn accounts_refresh(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> ApiRes<AccountSummary> {
    if state.vault.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            "ENCRYPTION_KEY is not configured".to_owned(),
        ));
    }
    if get_account(&state.pool, id)
        .await
        .map_err(db_err)?
        .is_none()
    {
        return Err((StatusCode::NOT_FOUND, format!("account {id} not found")));
    }
    state
        .get_valid_access_token_for_account(id, true)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    state.recompute_car_bindings().await;
    build_account_summaries(&state)
        .await
        .into_iter()
        .find(|a| a.id == id)
        .ok_or((StatusCode::NOT_FOUND, format!("account {id} not found")))
        .map(Json)
}

pub(crate) async fn accounts_sync(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> ApiRes<serde_json::Value> {
    if get_account(&state.pool, id)
        .await
        .map_err(db_err)?
        .is_none()
    {
        return Err((StatusCode::NOT_FOUND, format!("account {id} not found")));
    }
    let mut claimed = HashSet::new();
    let synced_cars = state
        .sync_single_account(id, &mut claimed)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    state.reconcile_vehicles(false).await;
    let accounts = build_account_summaries(&state).await;
    Ok(Json(serde_json::json!({
        "ok": true,
        "synced_cars": synced_cars,
        "accounts": accounts,
    })))
}

pub(crate) async fn put_car_account(
    State(state): State<Arc<AppState>>,
    Path(car_id): Path<i16>,
    Json(body): Json<CarAccountBody>,
) -> ApiRes<Vec<AccountSummary>> {
    set_car_account_override(&state.pool, car_id, body.account_id)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    state.reconcile_vehicles(false).await;
    Ok(Json(build_account_summaries(&state).await))
}
