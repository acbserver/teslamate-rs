//! Weather lookup, device tokens, pairing codes, and Web Push HTTP handlers
//! extracted from `web.rs`.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, FromRequest, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use ring::agreement::{ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey, agree_ephemeral};
use ring::rand::SystemRandom;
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
    let tokens = list_device_tokens(&state.analytics_pool)
        .await
        .map_err(db_err)?;
    let pairing_codes = list_pairing_codes(&state.analytics_pool)
        .await
        .map_err(db_err)?;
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

pub(crate) fn extract_pairing_client_key(
    headers: &HeaderMap,
    trust_proxy: bool,
    peer_addr: Option<SocketAddr>,
) -> String {
    // Prefer the rightmost X-Forwarded-For hop: Caddy, nginx and Cloudflare all append the
    // real peer there. X-Real-IP is only a fallback because proxies that do not set it
    // (Caddy, cloudflared) pass a client-supplied value straight through, which would let
    // a caller rotate it to escape the per-client pairing rate limit.
    if trust_proxy
        && let Some(ip) = headers
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                headers
                    .get("x-real-ip")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
    {
        return ip.to_owned();
    }
    peer_addr
        .map(|sa| sa.ip().to_string())
        .unwrap_or_else(|| "direct".to_owned())
}

pub(crate) async fn pairing_redeem(
    State(state): State<Arc<AppState>>,
    req: Request,
) -> ApiRes<serde_json::Value> {
    if !state.feature_prefs.read().await.device_tokens_enabled {
        return Err((
            StatusCode::FORBIDDEN,
            "Device pairing is disabled".to_owned(),
        ));
    }
    let trust_proxy =
        state.config.trust_proxy_headers || state.config.http_unix_socket().is_some();
    let peer_addr = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    let client_key = extract_pairing_client_key(req.headers(), trust_proxy, peer_addr);
    if !state.pair_limiter.lock().await.allow_for_client(&client_key) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pairing attempts".to_owned(),
        ));
    }
    let Json(body) = Json::<RedeemPairingBody>::from_request(req, &state)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.body_text()))?;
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
    let subs = list_push_subs(&state.analytics_pool).await.map_err(db_err)?;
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

fn decode_flexible_b64(raw: &str, field_name: &str) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim().trim_end_matches('=');
    if trimmed.is_empty() {
        return Err(format!("missing {field_name}"));
    }
    let normalized: String = trimmed
        .chars()
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            other => other,
        })
        .collect();
    URL_SAFE_NO_PAD
        .decode(normalized.as_bytes())
        .map_err(|_| format!("invalid base64 encoding for {field_name}"))
}

pub(crate) fn normalize_and_validate_push_keys(
    raw_p256dh: &str,
    raw_auth: &str,
) -> Result<(String, String), String> {
    let p256dh_bytes = decode_flexible_b64(raw_p256dh, "p256dh")?;
    if p256dh_bytes.len() != 65 || p256dh_bytes[0] != 0x04 {
        return Err("p256dh must be a 65-byte uncompressed P-256 public key".to_owned());
    }
    let rng = SystemRandom::new();
    let probe_priv = EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| "failed to initialize ECDH validator".to_owned())?;
    let peer_pub = UnparsedPublicKey::new(&ECDH_P256, &p256dh_bytes);
    agree_ephemeral(probe_priv, &peer_pub, |_| ())
        .map_err(|_| "p256dh is not a valid P-256 curve point".to_owned())?;

    let auth_bytes = decode_flexible_b64(raw_auth, "auth")?;
    if auth_bytes.len() != 16 {
        return Err("auth secret must decode to 16 bytes".to_owned());
    }

    Ok((
        URL_SAFE_NO_PAD.encode(&p256dh_bytes),
        URL_SAFE_NO_PAD.encode(&auth_bytes),
    ))
}

pub(crate) async fn push_subscribe(
    State(state): State<Arc<AppState>>,
    Json(body): Json<PushSubscribeBody>,
) -> ApiRes<serde_json::Value> {
    crate::web_push::validate_push_endpoint(&body.endpoint)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let (p256dh_norm, auth_norm) = normalize_and_validate_push_keys(&body.p256dh, &body.auth)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let row = upsert_push_sub(
        &state.pool,
        body.endpoint.trim(),
        &p256dh_norm,
        &auth_norm,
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

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use ring::rand::SecureRandom;

    #[test]
    fn extract_pairing_client_key_prioritizes_trusted_proxy_then_connect_info() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "198.51.100.9, 203.0.113.42".parse().unwrap());
        let peer: SocketAddr = "127.0.0.1:54321".parse().unwrap();

        // Untrusted proxy ignores spoofed X-Forwarded-For and uses TCP peer IP
        assert_eq!(
            extract_pairing_client_key(&headers, false, Some(peer)),
            "127.0.0.1"
        );
        // Untrusted proxy without TCP peer (should only happen in unit tests) falls back to direct
        assert_eq!(extract_pairing_client_key(&headers, false, None), "direct");
        // Trusted proxy (or Unix socket mode) uses rightmost X-Forwarded-For
        assert_eq!(
            extract_pairing_client_key(&headers, true, Some(peer)),
            "203.0.113.42"
        );
        // A client-supplied X-Real-IP must not override the proxy-appended XFF hop
        headers.insert("x-real-ip", "192.0.2.77".parse().unwrap());
        assert_eq!(
            extract_pairing_client_key(&headers, true, Some(peer)),
            "203.0.113.42"
        );
        // X-Real-IP is still honoured when the proxy sets only that header
        headers.remove("x-forwarded-for");
        assert_eq!(
            extract_pairing_client_key(&headers, true, Some(peer)),
            "192.0.2.77"
        );
    }

    #[test]
    fn normalize_and_validate_push_keys_accepts_padded_std_b64_and_rejects_bad_points() {
        let rng = SystemRandom::new();
        let priv_key = EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let pub_key = priv_key.compute_public_key().unwrap();
        let mut auth = [0u8; 16];
        rng.fill(&mut auth).unwrap();

        // Standard base64 with '+'/'/' and '=' padding is canonicalized to URL_SAFE_NO_PAD
        let p256dh_std = STANDARD.encode(pub_key.as_ref());
        let auth_std = STANDARD.encode(auth);
        let (p_norm, a_norm) =
            normalize_and_validate_push_keys(&p256dh_std, &auth_std).expect("valid keys");
        assert!(!p_norm.contains('=') && !p_norm.contains('+') && !p_norm.contains('/'));
        assert!(!a_norm.contains('=') && !a_norm.contains('+') && !a_norm.contains('/'));
        assert_eq!(URL_SAFE_NO_PAD.decode(&p_norm).unwrap(), pub_key.as_ref());
        assert_eq!(URL_SAFE_NO_PAD.decode(&a_norm).unwrap(), auth);

        // Off-curve 65-byte point starting with 0x04 must be rejected
        let mut off_curve = [0u8; 65];
        off_curve[0] = 0x04;
        let bad_p256dh = URL_SAFE_NO_PAD.encode(off_curve);
        assert!(normalize_and_validate_push_keys(&bad_p256dh, &a_norm).is_err());

        // Wrong auth secret length must be rejected
        let short_auth = URL_SAFE_NO_PAD.encode([1u8; 12]);
        assert!(normalize_and_validate_push_keys(&p_norm, &short_auth).is_err());
    }
}
