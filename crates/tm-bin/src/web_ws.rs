//! Live vehicle telemetry WebSocket endpoint (`/ws/live`) with bounded concurrency,
//! half-open peer liveness timeout, and instant Bearer device-token revocation teardown.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tokio::sync::OwnedSemaphorePermit;

use crate::actor::AppState;
use crate::device_auth::AuthPrincipal;

const WS_PING_INTERVAL_SECS: u64 = 45;
const WS_IDLE_LIVENESS_TIMEOUT_SECS: u64 = 110;
/// Upper bound for a single outbound frame write. A peer that keeps sending pings
/// but never reads would otherwise fill the TCP send window and park `socket.send`
/// forever, stalling liveness/revocation checks and pinning a `ws_semaphore` slot.
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(15);

/// Resolves to `true` only if `send_fut` completes successfully within `deadline`.
async fn send_within<F, E>(send_fut: F, deadline: Duration) -> bool
where
    F: std::future::Future<Output = Result<(), E>>,
{
    matches!(tokio::time::timeout(deadline, send_fut).await, Ok(Ok(())))
}

async fn send_bounded(socket: &mut WebSocket, msg: Message) -> bool {
    send_within(socket.send(msg), WS_SEND_TIMEOUT).await
}

pub(crate) async fn ws_live(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<AuthPrincipal>>,
) -> Response {
    let Ok(permit) = Arc::clone(&state.ws_semaphore).try_acquire_owned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many concurrent WebSocket connections",
        )
            .into_response();
    };
    let auth_principal = principal.map(|Extension(p)| p);
    ws.max_message_size(16 * 1024)
        .max_frame_size(16 * 1024)
        .on_upgrade(move |socket| handle_ws(socket, state, auth_principal, permit))
}

fn serialize_all_summaries(summaries: &HashMap<i16, tm_core::VehicleSummary>) -> Vec<Arc<str>> {
    summaries
        .values()
        .filter_map(|s| serde_json::to_string(s).ok().map(Arc::<str>::from))
        .collect()
}

async fn handle_ws(
    mut socket: WebSocket,
    state: Arc<AppState>,
    principal: Option<AuthPrincipal>,
    _permit: OwnedSemaphorePermit,
) {
    // Send initial snapshots immediately on connect
    let initial = {
        let map = state.summaries.read().await;
        serialize_all_summaries(&map)
    };
    for msg in initial {
        if !send_bounded(&mut socket, Message::Text(msg.as_ref().into())).await {
            return;
        }
    }

    let mut rx = state.ws_tx.subscribe();
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    let mut auth_rev_rx = state.auth_revocation_tx.subscribe();
    let mut ping_tick = tokio::time::interval(Duration::from_secs(WS_PING_INTERVAL_SECS));
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Consume the immediate t=0 tick so we don't emit an unnecessary ping right after connect.
    ping_tick.tick().await;
    let mut last_inbound = tokio::time::Instant::now();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = send_bounded(&mut socket, Message::Close(None)).await;
                    break;
                }
            }
            res = auth_rev_rx.changed() => {
                if res.is_err() {
                    break;
                }
                if let Some(AuthPrincipal::ReadOnlyToken { token_id, .. }) = &principal {
                    let tokens_enabled = state.feature_prefs.read().await.device_tokens_enabled;
                    let still_active = tokens_enabled
                        && tm_db::extensions::is_device_token_active(&state.pool, *token_id)
                            .await
                            .unwrap_or(false);
                    if !still_active {
                        let _ = send_bounded(&mut socket, Message::Close(None)).await;
                        break;
                    }
                }
            }
            _ = ping_tick.tick() => {
                if last_inbound.elapsed() > Duration::from_secs(WS_IDLE_LIVENESS_TIMEOUT_SECS) {
                    let _ = send_bounded(&mut socket, Message::Close(None)).await;
                    break;
                }
                if !send_bounded(&mut socket, Message::Ping(Vec::new().into())).await {
                    break;
                }
            }
            inbound = socket.recv() => {
                match inbound {
                    None | Some(Ok(Message::Close(_))) | Some(Err(_)) => break,
                    Some(Ok(_)) => {
                        last_inbound = tokio::time::Instant::now();
                    }
                }
            }
            res = rx.recv() => {
                match res {
                    Ok(json) => {
                        if !send_bounded(&mut socket, Message::Text(json.as_ref().into())).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "ws client lagged; resyncing full vehicle summaries");
                        let snapshots = {
                            let map = state.summaries.read().await;
                            serialize_all_summaries(&map)
                        };
                        let mut send_failed = false;
                        for msg in snapshots {
                            if !send_bounded(&mut socket, Message::Text(msg.as_ref().into())).await {
                                send_failed = true;
                                break;
                            }
                        }
                        if send_failed {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn send_within_gives_up_on_a_peer_that_never_drains() {
        let stuck = std::future::pending::<Result<(), ()>>();
        let started = std::time::Instant::now();
        assert!(!send_within(stuck, Duration::from_millis(50)).await);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(WS_SEND_TIMEOUT < Duration::from_secs(WS_IDLE_LIVENESS_TIMEOUT_SECS));
    }

    #[tokio::test]
    async fn send_within_reports_success_and_errors() {
        assert!(send_within(async { Ok::<(), ()>(()) }, WS_SEND_TIMEOUT).await);
        assert!(!send_within(async { Err::<(), ()>(()) }, WS_SEND_TIMEOUT).await);
    }
}
