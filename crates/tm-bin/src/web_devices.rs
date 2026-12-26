//! Weather lookup, device tokens, pairing codes, and Web Push HTTP handlers
//! extracted from `web.rs`.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use chrono::Utc;
use serde::Deserialize;
use tm_db::extensions::{
    create_device_token, create_pairing_code, delete_pairing_code, delete_push_sub,
    list_device_tokens, list_pairing_codes, list_push_subs, redeem_pairing_code,
    revoke_device_token, upsert_push_sub,
};

use crate::actor::AppState;
use crate::web::{ApiRes, db_err};

#[derive(Deserialize)]
pub(crate) struct WeatherQuery {
    lat: f64,
    lon: f64,
    ts_ms: i64,
}

pub(crate) async fn weather_lookup(
    State(state): State<Arc<AppState>>,
    Query(q): Query<WeatherQuery>,
) -> ApiRes<Option<tm_db::extensions::WeatherPoint>> {
    if !q.lat.is_finite()
        || !q.lon.is_finite()
        || !(-90.0..=90.0).contains(&q.lat)
        || !(-180.0..=180.0).contains(&q.lon)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid latitude or longitude".to_owned(),
        ));
    }
    let point = crate::weather::fetch_or_get_weather(&state, q.lat, q.lon, q.ts_ms).await;
    Ok(Json(point))
}

pub(crate) async fn device_tokens_list(
    State(state): State<Arc<AppState>>,
) -> ApiRes<serde_json::Value> {
    let tokens = list_device_tokens(&state.pool).await.map_err(db_err)?;
    let pairing_codes = list_pairing_codes(&state.pool).await.map_err(db_err)?;
    Ok(Json(serde_json::json!({
        "tokens": tokens,
        "pairing_codes": pairing_codes,
    })))
}

#[derive(Deserialize)]
pub(crate) struct CreateDeviceTokenBody {
    label: String,
    #[serde(default = "default_readonly_scope")]
    scope: String,
    expires_days: Option<i64>,
}

fn default_readonly_scope() -> String {
    "readonly".to_owned()
}

fn validate_token_scope(raw: &str) -> Result<&str, (StatusCode, String)> {
    let s = raw.trim();
    if matches!(s, "readonly" | "mcp") {
        Ok(s)
    } else {
        Err((
            StatusCode::BAD_REQUEST,
            "scope must be 'readonly' or 'mcp'".to_owned(),
        ))
    }
}

pub(crate) async fn device_tokens_create(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateDeviceTokenBody>,
) -> ApiRes<serde_json::Value> {
    if !state.feature_prefs.read().await.device_tokens_enabled {
        return Err((
            StatusCode::FORBIDDEN,
            "Device tokens are disabled".to_owned(),
        ));
    }
    let scope = validate_token_scope(&body.scope)?;
    let (plain, prefix, hash) = crate::device_auth::generate_device_token();
    let expires_at = body
        .expires_days
        .filter(|&d| d > 0 && d <= 3650)
        .map(|d| Utc::now().naive_utc() + chrono::Duration::days(d));
    let summary =
        create_device_token(&state.pool, &body.label, scope, &prefix, &hash, expires_at)
            .await
            .map_err(db_err)?;
    Ok(Json(serde_json::json!({
        "token": plain,
        "meta": summary,
    })))
}

pub(crate) async fn device_tokens_revoke(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> ApiRes<serde_json::Value> {
    let ok = revoke_device_token(&state.pool, id).await.map_err(db_err)?;
    state.verified_tokens.clear();
    state.bump_auth_revocation();
    Ok(Json(serde_json::json!({ "ok": ok })))
}

#[derive(Deserialize)]
pub(crate) struct CreatePairingCodeBody {
    label: String,
    #[serde(default = "default_readonly_scope")]
    scope: String,
    ttl_minutes: Option<i64>,
}

pub(crate) async fn pairing_codes_create(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreatePairingCodeBody>,
) -> ApiRes<serde_json::Value> {
    if !state.feature_prefs.read().await.device_tokens_enabled {
        return Err((
            StatusCode::FORBIDDEN,
            "Device tokens are disabled".to_owned(),
        ));
    }
    let scope = validate_token_scope(&body.scope)?;
    let (code, hash) = crate::device_auth::generate_pairing_code();
    let ttl = body.ttl_minutes.unwrap_or(15).clamp(1, 1440);
    let expires_at = Utc::now().naive_utc() + chrono::Duration::minutes(ttl);
    let meta = create_pairing_code(&state.pool, &body.label, scope, &hash, expires_at)
        .await
        .map_err(db_err)?;
    Ok(Json(serde_json::json!({
        "code": code,
        "meta": meta,
    })))
}

pub(crate) async fn pairing_codes_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> ApiRes<serde_json::Value> {
    let ok = delete_pairing_code(&state.pool, id).await.map_err(db_err)?;
    Ok(Json(serde_json::json!({ "ok": ok })))
}

#[derive(Deserialize)]
pub(crate) struct RedeemPairingBody {
    code: String,
}

pub(crate) async fn pairing_redeem(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<RedeemPairingBody>,
) -> ApiRes<serde_json::Value> {
    if !state.feature_prefs.read().await.device_tokens_enabled {
        return Err((
            StatusCode::FORBIDDEN,
            "Device pairing is disabled".to_owned(),
        ));
    }
    let client_key = if state.config.trust_proxy_headers {
        headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                headers
                    .get_all("x-forwarded-for")
                    .iter()
                    .next_back()
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.rsplit(',').next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("direct")
    } else {
        "direct"
    };
    if !state.pair_limiter.lock().await.allow_for_client(client_key) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pairing attempts".to_owned(),
        ));
    }
    let norm = crate::device_auth::normalize_pairing_code(&body.code);
    if norm.len() != 8 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid pairing code format".to_owned(),
        ));
    }
    let chash = crate::device_auth::sha256_hex(norm.as_bytes());
    let (plain, prefix, thash) = crate::device_auth::generate_device_token();
    let Some(meta) = redeem_pairing_code(&state.pool, &chash, &prefix, &thash)
        .await
        .map_err(db_err)?
    else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Pairing code invalid or expired".to_owned(),
        ));
    };
    Ok(Json(serde_json::json!({
        "token": plain,
        "meta": meta,
    })))
}

pub(crate) async fn push_config_get(
    State(state): State<Arc<AppState>>,
) -> ApiRes<serde_json::Value> {
    let pub_key = crate::web_push::ensure_vapid_public_key(&state)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let subs = list_push_subs(&state.pool).await.map_err(db_err)?;
    let safe_subs: Vec<serde_json::Value> = subs
        .into_iter()
        .map(|s| {
            let host = url::Url::parse(&s.endpoint)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .unwrap_or_else(|| "unknown".to_owned());
            serde_json::json!({
                "id": s.id,
                "endpoint_host": host,
                "label": s.label,
                "car_id": s.car_id,
                "enabled": s.enabled,
                "created_at": s.created_at,
                "last_sent_at": s.last_sent_at,
                "last_error": s.last_error,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "vapid_public_key": pub_key,
        "subscriptions": safe_subs,
    })))
}

#[derive(Deserialize)]
pub(crate) struct PushSubscribeBody {
    endpoint: String,
    p256dh: String,
    auth: String,
    #[serde(default)]
    label: String,
    car_id: Option<i16>,
}

pub(crate) async fn push_subscribe(
    State(state): State<Arc<AppState>>,
    Json(body): Json<PushSubscribeBody>,
) -> ApiRes<serde_json::Value> {
    crate::web_push::validate_push_endpoint(&body.endpoint)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let row = upsert_push_sub(
        &state.pool,
        &body.endpoint,
        &body.p256dh,
        &body.auth,
        &body.label,
        body.car_id,
    )
    .await
    .map_err(db_err)?;
    Ok(Json(serde_json::json!({ "id": row.id, "ok": true })))
}

pub(crate) async fn push_sub_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> ApiRes<serde_json::Value> {
    let ok = delete_push_sub(&state.pool, id).await.map_err(db_err)?;
    Ok(Json(serde_json::json!({ "ok": ok })))
}

pub(crate) async fn push_send_test(
    State(state): State<Arc<AppState>>,
) -> ApiRes<serde_json::Value> {
    let payload = crate::web_push::PushPayload {
        title: "TeslaMate-RS".to_owned(),
        body: "Test Web Push notification succeeded.".to_owned(),
        url: "/#/".to_owned(),
        tag: "test-push".to_owned(),
    };
    let results = crate::web_push::send_push_to_all(&state, None, &payload, true).await;
    Ok(Json(serde_json::json!({ "results": results })))
}
