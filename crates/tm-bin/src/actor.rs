use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use chrono::{NaiveDateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sqlx::PgPool;
use tokio::sync::{RwLock, broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use tm_core::units::miles_to_km;
use tm_core::{
    CarSettings, Effect, InputEvent, StreamBlindReason, StreamSnapshot, VehicleDataSnapshot,
    VehiclePhase, VehicleState, VehicleSummary, transition,
};
use tm_crypto_api::oauth::stream_url_for_token;
use tm_crypto_api::streaming::{StreamBlindKind, StreamSessionEnd, run_stream_session};
use tm_crypto_api::{ApiError, OwnerApiClient, StreamEvent, TelemetrySource, Vault};
use tm_db::accounts::{
    get_account, list_accounts, list_car_account_bindings, update_account_sync_status,
    upsert_car_account_binding,
};
use tm_db::queries::{
    CarUpsert, cancel_update, complete_charging_process, finish_update, get_latest_position,
    get_latest_vehicle_snapshot, insert_charge, list_cars_with_settings, list_geofences,
    list_open_charging_processes, list_open_drives, recalculate_efficiency,
    start_charging_process, start_drive, start_state, start_update, update_drive_addresses,
    upsert_car_discovered,
};
use crate::telemetry_convert::{
    api_vehicle_to_snapshot, build_charge, build_position, build_position_at,
    build_stream_position, map_api_err, should_use_srtm, to_dec, ts_ms_to_naive,
};
use crate::token_manager::TokenRefreshMode;
use tm_db::types::{CarWithSettings, GeofenceRow, StateStatus};
use tm_db::{CloseDriveOutcome, PositionBatcher, close_drive};
use tm_io::{MqttCommand, OsmGeocoder, SrtmReader, match_geofence};

use crate::cloud_backup::CloudBackupProgress;
use crate::config::AppConfig;
use crate::grafana_store::GrafanaStore;

#[derive(Clone, Debug)]
pub enum CarActorCmd {
    SuspendLogging,
    ResumeLogging,
    UpdateSettings(CarSettings),
    AccountUpdated,
    Stop,
}

#[derive(Clone, Debug)]
pub struct CachedTokenPair {
    pub access: String,
    pub refresh: String,
    pub region: String,
    pub exp_unix: Option<i64>,
    pub auth_failed: bool,
}

#[derive(Clone, Debug)]
pub struct CarBinding {
    pub account_id: i32,
    pub remote_eid: i64,
}

pub struct AppState {
    pub config: AppConfig,
    pub pool: PgPool,
    pub analytics_pool: PgPool,
    pub vault: Option<Vault>,
    pub http: reqwest::Client,
    pub owner_api: OwnerApiClient,
    pub geocoder: Arc<OsmGeocoder>,
    pub srtm: SrtmReader,
    pub terrain_notify: Arc<tokio::sync::Notify>,
    pub geofences: Arc<RwLock<Vec<GeofenceRow>>>,
    pub summaries: Arc<RwLock<HashMap<i16, VehicleSummary>>>,
    pub ws_tx: broadcast::Sender<Arc<str>>,
    pub mqtt_tx: Option<mpsc::Sender<VehicleSummary>>,
    pub mqtt_units_tx: watch::Sender<(String, String, String)>,
    pub mqtt_status: Arc<tm_io::MqttStatus>,
    pub car_cmds: Arc<RwLock<HashMap<i16, mpsc::Sender<CarActorCmd>>>>,
    pub account_locks: Arc<tokio::sync::Mutex<HashMap<i32, Arc<tokio::sync::Mutex<()>>>>>,
    pub token_cache: Arc<RwLock<HashMap<i32, CachedTokenPair>>>,
    pub failed_accounts: Arc<RwLock<HashSet<i32>>>,
    pub car_bindings: Arc<RwLock<HashMap<i16, CarBinding>>>,
    pub actor_handles: Arc<tokio::sync::Mutex<HashMap<i16, JoinHandle<()>>>>,
    pub active_drives: Arc<RwLock<HashMap<i16, Vec<i32>>>>,
    pub active_charges: Arc<RwLock<HashMap<i16, Vec<i32>>>>,
    pub shutdown_tx: watch::Sender<bool>,
    pub import_running: Arc<AtomicBool>,
    pub import_message: Arc<RwLock<Option<String>>>,
    pub backup_running: Arc<AtomicBool>,
    pub backup_message: Arc<RwLock<Option<String>>>,
    pub cloud_running: Arc<AtomicBool>,
    pub cloud_config_lock: Arc<tokio::sync::Mutex<()>>,
    pub cloud_progress: Arc<RwLock<CloudBackupProgress>>,
    pub grafana: Arc<GrafanaStore>,
    pub feature_prefs: Arc<RwLock<tm_db::extensions::FeaturePrefs>>,
    pub pair_limiter: Arc<tokio::sync::Mutex<crate::device_auth::PairingRateLimiter>>,
    pub verified_tokens: crate::device_auth::VerifiedTokenCache,
    pub weather_inflight: crate::weather::WeatherInflightMap,
    pub reconcile_lock: Arc<tokio::sync::Mutex<()>>,
    pub ws_semaphore: Arc<tokio::sync::Semaphore>,
    pub auth_revocation_tx: watch::Sender<u64>,
}

impl AppState {
    pub async fn active_record_ids(&self) -> (Vec<i32>, Vec<i32>) {
        let drives: Vec<i32> = self
            .active_drives
            .read()
            .await
            .values()
            .flatten()
            .copied()
            .collect();
        let charges: Vec<i32> = self
            .active_charges
            .read()
            .await
            .values()
            .flatten()
            .copied()
            .collect();
        (drives, charges)
    }

    async fn set_active_drives(&self, car_id: i16, ids: Vec<i32>) {
        let mut guard = self.active_drives.write().await;
        if ids.is_empty() {
            guard.remove(&car_id);
        } else {
            guard.insert(car_id, ids);
        }
    }

    async fn set_active_charges(&self, car_id: i16, ids: Vec<i32>) {
        let mut guard = self.active_charges.write().await;
        if ids.is_empty() {
            guard.remove(&car_id);
        } else {
            guard.insert(car_id, ids);
        }
    }

    pub fn bump_auth_revocation(&self) {
        let next = (*self.auth_revocation_tx.borrow()).wrapping_add(1);
        let _ = self.auth_revocation_tx.send(next);
    }

    pub async fn reload_geofences(&self) {
        match list_geofences(&self.pool).await {
            Ok(list) => {
                let mut changed_summaries = Vec::new();
                {
                    let mut summaries = self.summaries.write().await;
                    for sum in summaries.values_mut() {
                        if let (Some(lat), Some(lon)) = (sum.latitude, sum.longitude) {
                            let next_gf = match_geofence(&list, lat, lon).map(|g| g.name.clone());
                            if sum.geofence != next_gf {
                                sum.geofence = next_gf;
                                changed_summaries.push(sum.clone());
                            }
                        }
                    }
                }
                *self.geofences.write().await = list;
                for sum in changed_summaries {
                    if self.ws_tx.receiver_count() > 0
                        && let Ok(json) = serde_json::to_string(&sum)
                    {
                        let _ = self.ws_tx.send(Arc::<str>::from(json));
                    }
                    if let Some(ref tx) = self.mqtt_tx {
                        let _ = tx.try_send(sum);
                    }
                }
            }
            Err(e) => {
                warn!(error = %e, "failed to reload geofences cache");
            }
        }
    }

    pub(crate) async fn lock_for_account(&self, account_id: i32) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.account_locks.lock().await;
        Arc::clone(
            map.entry(account_id)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    pub async fn invalidate_account_cache(&self, account_id: i32) {
        self.token_cache.write().await.remove(&account_id);
        self.failed_accounts.write().await.remove(&account_id);
    }

    pub async fn mark_account_auth_failed(&self, account_id: i32, msg: &str) {
        self.failed_accounts.write().await.insert(account_id);
        if let Some(entry) = self.token_cache.write().await.get_mut(&account_id) {
            entry.auth_failed = true;
        }
        let _ = update_account_sync_status(&self.pool, account_id, false, Some(msg)).await;
        self.recompute_car_bindings().await;
    }

    pub async fn try_recompute_car_bindings(&self) -> Result<(), String> {
        let accounts = list_accounts(&self.pool)
            .await
            .map_err(|e| format!("list_accounts failed: {e}"))?;
        let bindings = list_car_account_bindings(&self.pool)
            .await
            .map_err(|e| format!("list_car_account_bindings failed: {e}"))?;
        let cars = list_cars_with_settings(&self.pool)
            .await
            .map_err(|e| format!("list_cars_with_settings failed: {e}"))?;
        let cache = self.token_cache.read().await;
        let failed = self.failed_accounts.read().await;

        let acct_map: HashMap<i32, &tm_db::types::AccountRow> = accounts
            .iter()
            .filter(|a| a.enabled && a.refresh.is_some())
            .filter(|a| !failed.contains(&a.id) && !cache.get(&a.id).is_some_and(|c| c.auth_failed))
            .map(|a| (a.id, a))
            .collect();

        let mut best: HashMap<i16, (bool, bool, i32, CarBinding)> = HashMap::new();
        for b in bindings {
            let Some(acc) = acct_map.get(&b.account_id) else {
                continue;
            };
            let key = (b.manual_override, acc.is_primary, -acc.id);
            let replace = match best.get(&b.car_id) {
                None => true,
                Some((m, p, neg_id, _)) => key > (*m, *p, *neg_id),
            };
            if replace {
                best.insert(
                    b.car_id,
                    (
                        b.manual_override,
                        acc.is_primary,
                        -acc.id,
                        CarBinding {
                            account_id: b.account_id,
                            remote_eid: b.remote_eid,
                        },
                    ),
                );
            }
        }

        let mut resolved: HashMap<i16, CarBinding> = best
            .into_iter()
            .map(|(cid, (_, _, _, binding))| (cid, binding))
            .collect();

        // Legacy fallback: bind any unbound car to the primary active account using car.eid
        if let Some(fallback_acc) = accounts.iter().find(|a| {
            a.enabled
                && a.refresh.is_some()
                && !failed.contains(&a.id)
                && !cache.get(&a.id).is_some_and(|c| c.auth_failed)
        }) {
            for cws in &cars {
                resolved.entry(cws.car.id).or_insert(CarBinding {
                    account_id: fallback_acc.id,
                    remote_eid: cws.car.eid,
                });
            }
        }
        drop(failed);
        drop(cache);

        *self.car_bindings.write().await = resolved;
        Ok(())
    }

    pub async fn recompute_car_bindings(&self) {
        if let Err(e) = self.try_recompute_car_bindings().await {
            warn!(error = %e, "recompute_car_bindings skipped due to DB error; preserving existing bindings");
        }
    }

    pub async fn sync_single_account(&self, account_id: i32, claimed_vins: &mut HashSet<String>) -> Result<usize, String> {
        if self.config.disable_tesla_api {
            return Ok(0);
        }
        let acc = get_account(&self.pool, account_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "account not found".to_owned())?;
        if !acc.enabled || acc.refresh.is_none() {
            return Ok(0);
        }
        let token = match self.get_valid_access_token_for_account(account_id, false).await {
            Ok(t) => t,
            Err(e) => {
                let msg = format!("{e}");
                let _ = update_account_sync_status(&self.pool, account_id, false, Some(&msg)).await;
                return Err(msg);
            }
        };
        let api_cars = match self.owner_api.list_vehicles(&token).await {
            Ok(v) => v,
            Err(ApiError::Unauthorized) => {
                let retry_tok = match self.get_access_token_with_mode(account_id, TokenRefreshMode::FailedToken(&token)).await {
                    Ok(t) => t,
                    Err(e) => {
                        let msg = format!("{e}");
                        let _ = update_account_sync_status(&self.pool, account_id, false, Some(&msg)).await;
                        return Err(msg);
                    }
                };
                match self.owner_api.list_vehicles(&retry_tok).await {
                    Ok(v) => v,
                    Err(e) => {
                        let msg = format!("{e}");
                        let _ = update_account_sync_status(&self.pool, account_id, false, Some(&msg)).await;
                        return Err(msg);
                    }
                }
            }
            Err(e) => {
                let msg = format!("{e}");
                let _ = update_account_sync_status(&self.pool, account_id, false, Some(&msg)).await;
                return Err(msg);
            }
        };

        let mut count = 0usize;
        for v in api_cars {
            let allow_eid_update = !claimed_vins.contains(&v.vin);
            if let Ok(cws) = upsert_car_discovered(
                &self.pool,
                &CarUpsert {
                    eid: v.id,
                    vid: v.vehicle_id,
                    vin: v.vin.clone(),
                    name: v.display_name,
                    model: v.vehicle_config.as_ref().and_then(|c| c.car_type.clone()),
                    trim_badging: v
                        .vehicle_config
                        .as_ref()
                        .and_then(|c| c.trim_badging.clone()),
                    marketing_name: None,
                    exterior_color: v
                        .vehicle_config
                        .as_ref()
                        .and_then(|c| c.exterior_color.clone()),
                    spoiler_type: v
                        .vehicle_config
                        .as_ref()
                        .and_then(|c| c.spoiler_type.clone()),
                    wheel_type: v
                        .vehicle_config
                        .as_ref()
                        .and_then(|c| c.wheel_type.clone()),
                },
                allow_eid_update,
            )
            .await
            {
                claimed_vins.insert(v.vin);
                let _ = upsert_car_account_binding(&self.pool, cws.car.id, account_id, v.id).await;
                count += 1;
            }
        }
        self.failed_accounts.write().await.remove(&account_id);
        if let Some(entry) = self.token_cache.write().await.get_mut(&account_id) {
            entry.auth_failed = false;
        }
        let _ = update_account_sync_status(&self.pool, account_id, true, None).await;
        Ok(count)
    }

    pub async fn try_sync_cars_from_api(&self) -> Result<Vec<CarWithSettings>, String> {
        if !self.config.disable_tesla_api {
            let accounts = list_accounts(&self.pool)
                .await
                .map_err(|e| format!("list_accounts failed: {e}"))?;
            let mut claimed_vins = HashSet::new();
            for acc in accounts {
                if !acc.enabled || acc.refresh.is_none() {
                    continue;
                }
                if let Err(err) = self.sync_single_account(acc.id, &mut claimed_vins).await {
                    warn!(account_id = acc.id, label = %acc.label, error = %err, "vehicle discovery failed for account");
                }
            }
        }
        self.try_recompute_car_bindings().await?;
        list_cars_with_settings(&self.pool)
            .await
            .map_err(|e| format!("list_cars_with_settings failed: {e}"))
    }

    pub async fn try_reconcile_vehicles(self: &Arc<Self>, resync_api: bool) -> Result<(), String> {
        let _reconcile_guard = self.reconcile_lock.lock().await;
        let cars = if resync_api {
            self.try_sync_cars_from_api().await?
        } else {
            self.try_recompute_car_bindings().await?;
            list_cars_with_settings(&self.pool)
                .await
                .map_err(|e| format!("list_cars_with_settings failed: {e}"))?
        };

        let enabled_ids: HashSet<i16> = cars
            .iter()
            .filter(|c| c.settings.enabled)
            .map(|c| c.car.id)
            .collect();

        // Stop actors for disabled/deleted cars
        let to_stop: Vec<i16> = {
            let cmds = self.car_cmds.read().await;
            cmds.keys()
                .copied()
                .filter(|cid| !enabled_ids.contains(cid))
                .collect()
        };
        for cid in to_stop {
            self.stop_actor(cid).await;
        }

        // Prune any panicked/finished vehicle actors so they are respawned below
        let finished_ids: Vec<(i16, JoinHandle<()>)> = {
            let mut handles = self.actor_handles.lock().await;
            let done: Vec<i16> = handles
                .iter()
                .filter_map(|(&cid, h)| h.is_finished().then_some(cid))
                .collect();
            done.into_iter()
                .filter_map(|cid| handles.remove(&cid).map(|h| (cid, h)))
                .collect()
        };
        for (cid, h) in finished_ids {
            self.car_cmds.write().await.remove(&cid);
            if let Err(e) = h.await {
                error!(car_id = cid, error = %e, "vehicle actor exited unexpectedly; respawning on reconcile");
            }
        }

        // Spawn actors for newly enabled/discovered cars (never once shutdown has begun:
        // `shutdown_all_actors` may already have drained the handle map)
        let mut newly_spawned = HashSet::new();
        if !*self.shutdown_tx.borrow() {
            let mut handles = self.actor_handles.lock().await;
            for cws in cars {
                if !cws.settings.enabled || handles.contains_key(&cws.car.id) {
                    continue;
                }
                let (tx, rx) = mpsc::channel(32);
                self.car_cmds.write().await.insert(cws.car.id, tx);
                let st = Arc::clone(self);
                let cid = cws.car.id;
                newly_spawned.insert(cid);
                handles.insert(cid, tokio::spawn(run_vehicle_actor(st, cws, rx)));
            }
        }
        // Wake existing actors (including unhealthy ones waiting on retry) when bindings/accounts change
        let cmds: Vec<(i16, mpsc::Sender<CarActorCmd>)> = {
            let guard = self.car_cmds.read().await;
            guard.iter().map(|(&id, tx)| (id, tx.clone())).collect()
        };
        for (cid, tx) in cmds {
            if !newly_spawned.contains(&cid) {
                let _ = tx.try_send(CarActorCmd::AccountUpdated);
            }
        }
        Ok(())
    }

    async fn stop_actor(&self, cid: i16) {
        // Bind first: an `if let` scrutinee guard would stay locked across the awaits below.
        let tx = self.car_cmds.write().await.remove(&cid);
        if let Some(tx) = tx {
            let _ = tx.send(CarActorCmd::Stop).await;
        }
        let handle = self.actor_handles.lock().await.remove(&cid);
        if let Some(h) = handle {
            let _ = h.await;
        }
    }

    pub async fn reconcile_vehicles(self: &Arc<Self>, resync_api: bool) {
        if let Err(e) = self.try_reconcile_vehicles(resync_api).await {
            warn!(error = %e, resync_api, "reconcile_vehicles aborted due to error; preserving existing actors");
        }
    }

    pub async fn shutdown_all_actors(&self) {
        let handles: Vec<(i16, JoinHandle<()>)> = {
            let mut guard = self.actor_handles.lock().await;
            guard.drain().collect()
        };
        for (cid, h) in handles {
            if let Err(e) = h.await {
                error!(car_id = cid, error = %e, "vehicle actor join error during shutdown");
            }
        }
    }
}

/// `watch::Sender::subscribe` marks the current value as seen, so a task subscribing after
/// shutdown was signalled would never observe `changed()` and keep running. Re-flag it.
fn subscribe_shutdown(tx: &watch::Sender<bool>) -> watch::Receiver<bool> {
    let mut rx = tx.subscribe();
    if *rx.borrow() {
        rx.mark_changed();
    }
    rx
}

const ACTOR_HEALTH_CHECK_SECS: u64 = 60;

fn any_actor_finished(handles: &HashMap<i16, JoinHandle<()>>) -> bool {
    handles.values().any(JoinHandle::is_finished)
}

fn reconcile_backoff_secs(consecutive_failures: u32) -> u64 {
    if consecutive_failures == 0 {
        1800
    } else {
        30u64
            .saturating_mul(1u64 << (consecutive_failures - 1).min(6))
            .min(1800)
    }
}

pub async fn start_vehicle_supervisor(
    state: Arc<AppState>,
    mut mqtt_cmd_rx: mpsc::Receiver<MqttCommand>,
) -> Vec<JoinHandle<()>> {
    let initial_failed = if let Err(e) = state.try_reconcile_vehicles(true).await {
        warn!(error = %e, "initial reconcile_vehicles failed; will retry with backoff");
        true
    } else {
        false
    };
    let mut supervisor_handles = Vec::new();

    // Forward MQTT logging commands to target vehicle actor
    let cmd_map = Arc::clone(&state.car_cmds);
    let mut shutdown_rx = subscribe_shutdown(&state.shutdown_tx);
    supervisor_handles.push(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                maybe_cmd = mqtt_cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else { break; };
                    let (car_id, actor_cmd) = match cmd {
                        MqttCommand::SuspendLogging { car_id } => (car_id, CarActorCmd::SuspendLogging),
                        MqttCommand::ResumeLogging { car_id } => (car_id, CarActorCmd::ResumeLogging),
                    };
                    if let Some(tx) = cmd_map.read().await.get(&car_id).cloned()
                        && let Err(e) = tx.try_send(actor_cmd)
                    {
                        warn!(car_id, error = %e, "dropping MQTT command: vehicle actor queue full or closed");
                    }
                }
            }
        }
    }));

    // Periodic multi-account vehicle discovery & shared-car binding reconcile (every 30 min, exponential backoff on DB errors)
    let sup_state = Arc::clone(&state);
    let mut sup_shut = subscribe_shutdown(&state.shutdown_tx);
    supervisor_handles.push(tokio::spawn(async move {
        let mut consecutive_failures = u32::from(initial_failed);
        let mut next_reconcile = tokio::time::Instant::now()
            + Duration::from_secs(reconcile_backoff_secs(consecutive_failures));
        // A panicked vehicle actor is otherwise only respawned by the 30-min reconcile.
        let mut health = tokio::time::interval(Duration::from_secs(ACTOR_HEALTH_CHECK_SECS));
        health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        health.tick().await;
        loop {
            tokio::select! {
                _ = sup_shut.changed() => {
                    if *sup_shut.borrow() {
                        break;
                    }
                }
                _ = health.tick() => {
                    let dead = any_actor_finished(&*sup_state.actor_handles.lock().await);
                    if dead && !*sup_shut.borrow() {
                        warn!("vehicle actor exited unexpectedly; reconciling to respawn it");
                        sup_state.reconcile_vehicles(false).await;
                    }
                }
                () = tokio::time::sleep_until(next_reconcile) => {
                    match sup_state.try_reconcile_vehicles(true).await {
                        Ok(()) => {
                            consecutive_failures = 0;
                        }
                        Err(e) => {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            warn!(
                                error = %e,
                                consecutive_failures,
                                next_retry_secs = reconcile_backoff_secs(consecutive_failures),
                                "periodic reconcile_vehicles failed; keeping existing actors and backing off"
                            );
                        }
                    }
                    next_reconcile = tokio::time::Instant::now()
                        + Duration::from_secs(reconcile_backoff_secs(consecutive_failures));
                }
            }
        }
    }));

    supervisor_handles
}

async fn stop_stream_handle_wait(handle: Option<(watch::Sender<bool>, JoinHandle<()>)>) {
    if let Some((stop_tx, mut jh)) = handle {
        let _ = stop_tx.send(true);
        tokio::select! {
            _ = &mut jh => {}
            _ = tokio::time::sleep(Duration::from_millis(1500)) => {
                jh.abort();
            }
        }
    }
}

fn stop_stream_handle(handle: Option<(watch::Sender<bool>, JoinHandle<()>)>) {
    if handle.is_some() {
        tokio::spawn(stop_stream_handle_wait(handle));
    }
}

async fn flush_batcher_with_retry(batcher: &mut PositionBatcher, car_id: i16, stage: &str) {
    if batcher.pending_len() == 0 {
        return;
    }
    for (attempt, backoff_ms) in [(1u8, 200u64), (2, 500), (3, 1000), (4, 0)] {
        match batcher.flush().await {
            Ok(_) => return,
            Err(e) if backoff_ms > 0 => {
                warn!(
                    car_id,
                    stage,
                    attempt,
                    pending = batcher.pending_len(),
                    error = %e,
                    "position flush failed during teardown; retrying"
                );
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            }
            Err(e) => {
                error!(
                    car_id,
                    stage,
                    unflushed = batcher.pending_len(),
                    error = %e,
                    "position flush failed after retries"
                );
            }
        }
    }
}

async fn run_vehicle_actor(
    app: Arc<AppState>,
    cws: CarWithSettings,
    mut cmd_rx: mpsc::Receiver<CarActorCmd>,
) {
    let car = cws.car;
    let mut settings = CarSettings {
        suspend_min: cws.settings.suspend_min,
        suspend_after_idle_min: cws.settings.suspend_after_idle_min,
        req_not_unlocked: cws.settings.req_not_unlocked,
        free_supercharging: cws.settings.free_supercharging,
        use_streaming_api: cws.settings.use_streaming_api,
        lfp_battery: cws.settings.lfp_battery,
    };

    let epoch = Instant::now();
    let now_ms = || epoch.elapsed().as_millis() as u64;

    let mut machine_state = VehicleState::new(now_ms());
    let mut summary = VehicleSummary {
        car_id: car.id,
        vin: car.vin.clone(),
        display_name: car.name.clone(),
        state: "online".to_owned(),
        since_unix_ms: Utc::now().timestamp_millis(),
        healthy: true,
        model: car.model.clone(),
        trim_badging: car.trim_badging.clone(),
        exterior_color: car.exterior_color.clone(),
        wheel_type: car.wheel_type.clone(),
        spoiler_type: car.spoiler_type.clone(),
        ..Default::default()
    };

    let mut batcher = PositionBatcher::new_live_vehicle(app.pool.clone());
    let mut last_data: Option<VehicleDataSnapshot> = None;
    let mut pending_close_drives: VecDeque<i32> = VecDeque::new();
    let mut pending_complete_charges: VecDeque<i32> = VecDeque::new();
    let mut consecutive_401s: u8 = 0;
    let mut last_charge_ts_ms: Option<i64> = None;
    let mut parked_baseline_soc: Option<(i16, NaiveDateTime)> = None;
    let (stream_tx, mut stream_rx) = mpsc::channel::<(u64, StreamEvent)>(64);
    let mut stream_gen: u64 = 0;
    let mut stream_account_id: Option<i32> = None;
    let mut stream_task: Option<(watch::Sender<bool>, JoinHandle<()>)> = None;
    let mut shutdown_rx = subscribe_shutdown(&app.shutdown_tx);

    // Recover IDs of recent in-flight drives/charges for verification after PollVehicleSummary;
    // never jump straight into Driving/Charging before confirming online state.
    let now_naive = Utc::now().naive_utc();
    if let Ok(open_drives) = list_open_drives(&app.pool, car.id).await {
        for (did, start_date, pos_count, last_pos_date) in open_drives {
            let ref_dt = last_pos_date.unwrap_or(start_date);
            let age = now_naive.signed_duration_since(ref_dt);
            if pos_count >= 2
                && age < chrono::Duration::minutes(15)
                && machine_state.active_drive_id.is_none()
            {
                machine_state.active_drive_id = Some(did);
                info!(car_id = car.id, drive_id = did, pos_count, "queued recent open drive for online verification");
            } else {
                match close_drive(&app.pool, did).await {
                    Ok(CloseDriveOutcome::Deleted) => {
                        info!(car_id = car.id, drive_id = did, "deleted stale empty open drive on startup");
                    }
                    Ok(CloseDriveOutcome::Closed(d)) => {
                        info!(car_id = car.id, drive_id = did, "closed stale open drive on startup");
                        app.terrain_notify.notify_one();
                        if let (Some(sp), Some(ep)) = (d.start_position_id, d.end_position_id) {
                            let pool = app.pool.clone();
                            let geo = Arc::clone(&app.geocoder);
                            tokio::spawn(async move {
                                let start_addr = lookup_pos_addr(&pool, &geo, sp).await;
                                let end_addr = lookup_pos_addr(&pool, &geo, ep).await;
                                let _ = update_drive_addresses(&pool, did, start_addr, end_addr).await;
                            });
                        }
                    }
                    Err(e) => {
                        warn!(car_id = car.id, drive_id = did, error = %e, "failed to clean stale open drive");
                    }
                }
            }
        }
    }
    if let Ok(open_charges) = list_open_charging_processes(&app.pool, car.id).await {
        for (cid, start_date, sample_count, last_date) in open_charges {
            let ref_dt = last_date.unwrap_or(start_date);
            let age = now_naive.signed_duration_since(ref_dt);
            if sample_count > 0
                && age < chrono::Duration::minutes(10)
                && machine_state.active_charging_id.is_none()
                && machine_state.active_drive_id.is_none()
            {
                machine_state.active_charging_id = Some(cid);
                info!(car_id = car.id, charging_id = cid, sample_count, "queued recent open charge for online verification");
            } else if let Err(e) = complete_charging_process(&app.pool, cid).await {
                warn!(car_id = car.id, charging_id = cid, error = %e, "failed to close stale charging process");
            } else {
                finalize_completed_charge(&app, car.id, cid).await;
            }
        }
    }

    let mut synced_drive_ids: Vec<i32> = machine_state.active_drive_id.into_iter().collect();
    let mut synced_charge_ids: Vec<i32> = machine_state.active_charging_id.into_iter().collect();
    if !synced_drive_ids.is_empty() {
        app.set_active_drives(car.id, synced_drive_ids.clone()).await;
    }
    if !synced_charge_ids.is_empty() {
        app.set_active_charges(car.id, synced_charge_ids.clone()).await;
    }

    let mut next_fetch_at = if app.config.disable_tesla_api {
        tokio::time::Instant::now() + Duration::from_secs(86_400 * 365)
    } else {
        tokio::time::Instant::now()
    };
    let mut store_pos_interval = tokio::time::interval(Duration::from_secs(300));
    store_pos_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Hydrate summary from indexed DB snapshot so sleeping vehicles display immediately on boot
    let mut hydrated_state: Option<String> = None;
    let mut hydrated_since_ms: Option<i64> = None;
    if let Ok(Some(snap)) = get_latest_vehicle_snapshot(&app.pool, car.id).await {
        summary.latitude = snap.latitude;
        summary.longitude = snap.longitude;
        summary.battery_level = snap.battery_level;
        summary.usable_battery_level = snap.usable_battery_level;
        summary.ideal_battery_range_km = snap.ideal_battery_range_km;
        summary.rated_battery_range_km = snap.rated_battery_range_km;
        summary.est_battery_range_km = snap.est_battery_range_km;
        summary.odometer = snap.odometer;
        summary.outside_temp = snap.outside_temp;
        summary.inside_temp = snap.inside_temp;
        summary.speed = snap.speed;
        summary.power = snap.power;
        summary.elevation = snap.elevation;
        summary.tpms_pressure_fl = snap.tpms_pressure_fl;
        summary.tpms_pressure_fr = snap.tpms_pressure_fr;
        summary.tpms_pressure_rl = snap.tpms_pressure_rl;
        summary.tpms_pressure_rr = snap.tpms_pressure_rr;
        summary.version = snap
            .sw_version
            .as_deref()
            .and_then(|v| v.split(' ').next())
            .map(ToOwned::to_owned);
        if let (Some(lat), Some(lon)) = (snap.latitude, snap.longitude) {
            let gfs = app.geofences.read().await;
            summary.geofence = match_geofence(&gfs, lat, lon).map(|g| g.name.clone());
        }
        if let Some(ref st) = snap.state {
            summary.state = st.clone();
            hydrated_state = Some(st.clone());
        }
        let since = snap
            .state_since
            .map(|d| d.and_utc().timestamp_millis())
            .unwrap_or_else(|| snap.date.and_utc().timestamp_millis());
        summary.since_unix_ms = since;
        hydrated_since_ms = Some(since);
    }

    // Publish initial summary (and MQTT initial retained snapshot if online)
    let mut hydrated_consumed = false;
    let mut last_broadcast_summary = Some(summary.clone());
    let mut batch_flush_failures: u32 = 0;
    let mut batch_flush_backoff_until: Option<tokio::time::Instant> = None;
    let stream_tag = if app.config.tesla_wss_use_vin {
        car.vin.clone()
    } else {
        car.vid.to_string()
    };
    let spawn_stream_for_account = |account_id: i32,
                                    stream_gen: &mut u64,
                                    stream_task: &mut Option<(watch::Sender<bool>, JoinHandle<()>)>,
                                    stream_account_id: &mut Option<i32>,
                                    machine_state: &mut VehicleState,
                                    reset_blind: bool| {
        *stream_gen = stream_gen.wrapping_add(1);
        stop_stream_handle(stream_task.take());
        machine_state.stream_connected = false;
        if reset_blind {
            machine_state.stream_blind = None;
            machine_state.stream_heard_at_ms = Some(now_ms());
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        let jh = tokio::spawn(run_stream_supervisor(
            Arc::clone(&app),
            car.id,
            account_id,
            stream_tag.clone(),
            *stream_gen,
            stream_tx.clone(),
            stop_rx,
        ));
        *stream_account_id = Some(account_id);
        *stream_task = Some((stop_tx, jh));
    };
    app.summaries
        .write()
        .await
        .insert(car.id, summary.clone());
    if let Some(ref tx) = app.mqtt_tx {
        let _ = tx.try_send(summary.clone());
    }

    loop {
        let mut pending_events: Vec<InputEvent> = Vec::new();
        let base_batch_deadline = if !pending_close_drives.is_empty()
            || !pending_complete_charges.is_empty()
        {
            Some(tokio::time::Instant::now() + Duration::from_secs(2))
        } else {
            batcher
                .next_flush_deadline()
                .map(tokio::time::Instant::from_std)
        };
        let next_batch_deadline = match (base_batch_deadline, batch_flush_backoff_until) {
            (Some(d), Some(bo)) => Some(d.max(bo)),
            (Some(d), None) => Some(d),
            (None, _) => None,
        };

        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!(car_id = car.id, pending = batcher.pending_len(), "flushing buffered positions before shutdown");
                    flush_batcher_with_retry(&mut batcher, car.id, "shutdown").await;
                    app.set_active_drives(car.id, Vec::new()).await;
                    app.set_active_charges(car.id, Vec::new()).await;
                    stop_stream_handle_wait(stream_task.take()).await;
                    break;
                }
            }
            _ = tokio::time::sleep_until(next_fetch_at) => {
                pending_events.push(InputEvent::FetchTick);
                // Guard against tight spin if transition doesn't reschedule
                next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(15);
            }
            _ = store_pos_interval.tick() => {
                pending_events.push(InputEvent::StorePositionTick);
            }
            _ = async {
                match next_batch_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let mut retry_failed_this_tick = false;
                if batcher.should_flush(Instant::now()) {
                    match batcher.flush().await {
                        Ok(_) => {
                            batch_flush_failures = 0;
                            batch_flush_backoff_until = None;
                        }
                        Err(e) => {
                            retry_failed_this_tick = true;
                            let backoff_secs = bump_retry_backoff(
                                &mut batch_flush_failures,
                                &mut batch_flush_backoff_until,
                            );
                            warn!(
                                car_id = car.id,
                                error = %e,
                                backoff_secs,
                                "periodic position batch flush failed; backing off"
                            );
                        }
                    }
                }
                while !retry_failed_this_tick
                    && let Some(&did) = pending_close_drives.front()
                {
                    if let Err(e) = batcher.flush().await {
                        retry_failed_this_tick = true;
                        let backoff_secs = bump_retry_backoff(
                            &mut batch_flush_failures,
                            &mut batch_flush_backoff_until,
                        );
                        warn!(car_id = car.id, drive_id = did, error = %e, backoff_secs, "retry flush before close_drive failed");
                        break;
                    }
                    match close_drive(&app.pool, did).await {
                        Ok(CloseDriveOutcome::Closed(d)) => {
                            batch_flush_failures = 0;
                            batch_flush_backoff_until = None;
                            info!(car_id = car.id, drive_id = did, distance_km = ?d.distance, "closed drive");
                            app.terrain_notify.notify_one();
                            pending_close_drives.pop_front();
                            if let (Some(sp), Some(ep)) = (d.start_position_id, d.end_position_id) {
                                let pool = app.pool.clone();
                                let geo = Arc::clone(&app.geocoder);
                                tokio::spawn(async move {
                                    let start_addr = lookup_pos_addr(&pool, &geo, sp).await;
                                    let end_addr = lookup_pos_addr(&pool, &geo, ep).await;
                                    let _ = update_drive_addresses(&pool, did, start_addr, end_addr).await;
                                });
                            }
                        }
                        Ok(CloseDriveOutcome::Deleted) => {
                            batch_flush_failures = 0;
                            batch_flush_backoff_until = None;
                            info!(car_id = car.id, drive_id = did, "deleted short or empty drive");
                            pending_close_drives.pop_front();
                        }
                        Err(e) => {
                            retry_failed_this_tick = true;
                            let backoff_secs = bump_retry_backoff(
                                &mut batch_flush_failures,
                                &mut batch_flush_backoff_until,
                            );
                            warn!(car_id = car.id, drive_id = did, error = %e, backoff_secs, "retry close_drive failed; backing off");
                            break;
                        }
                    }
                }
                while !retry_failed_this_tick
                    && let Some(&cid) = pending_complete_charges.front()
                {
                    match complete_charging_process(&app.pool, cid).await {
                        Ok(_) => {
                            batch_flush_failures = 0;
                            batch_flush_backoff_until = None;
                            pending_complete_charges.pop_front();
                            finalize_completed_charge(&app, car.id, cid).await;
                        }
                        Err(e) => {
                            let backoff_secs = bump_retry_backoff(
                                &mut batch_flush_failures,
                                &mut batch_flush_backoff_until,
                            );
                            warn!(car_id = car.id, charging_id = cid, error = %e, backoff_secs, "retry complete_charging_process failed; backing off");
                            break;
                        }
                    }
                }
            }
            Some((ev_gen, ev)) = stream_rx.recv() => {
                if ev_gen != stream_gen {
                    continue;
                }
                match ev {
                    StreamEvent::Connected => {
                        pending_events.push(InputEvent::StreamConnected);
                    }
                    StreamEvent::Blind(kind) => {
                        let reason = match kind {
                            StreamBlindKind::Connection => StreamBlindReason::Connection,
                            StreamBlindKind::Garbled => StreamBlindReason::Garbled,
                            StreamBlindKind::TooManyDisconnects => StreamBlindReason::TooManyDisconnects,
                            StreamBlindKind::TokensExpired => StreamBlindReason::TokensExpired,
                        };
                        pending_events.push(InputEvent::StreamBlind(reason));
                    }
                    StreamEvent::Frame(f) => {
                        let max_valid_ts = Utc::now().timestamp_millis() + 5 * 60_000;
                        if f.timestamp_ms > max_valid_ts {
                            warn!(
                                car_id = car.id,
                                frame_ts_ms = f.timestamp_ms,
                                "dropping streaming frame with corrupted future timestamp (>5m ahead of wall clock)"
                            );
                            continue;
                        }
                        let clean_stream_odo = tm_core::types::sanitize_odometer_km(
                            machine_state.last_odometer_km.or(summary.odometer),
                            f.odometer_mi.map(miles_to_km),
                        );
                        let snap = StreamSnapshot {
                            timestamp_ms: f.timestamp_ms,
                            speed_kmh: f.speed_mph.map(|m| miles_to_km(m).round() as i16),
                            odometer_km: clean_stream_odo,
                            soc: f.soc,
                            elevation_m: f.elevation_m,
                            heading: f.heading.or(f.est_heading),
                            latitude: f.est_lat,
                            longitude: f.est_lng,
                            power_kw: f.power_kw,
                            shift_state: f.shift_state.clone(),
                            rated_range_km: f.range_mi.map(miles_to_km),
                            est_range_km: f.est_range_mi.map(miles_to_km),
                        };
                        let stale_vs_poll = matches!(
                            machine_state.phase,
                            VehiclePhase::Online | VehiclePhase::Suspended
                        ) && machine_state
                            .last_poll_ts_ms
                            .is_some_and(|ts| snap.timestamp_ms < ts);
                        if !stale_vs_poll
                            && machine_state
                                .last_stream_ts_ms
                                .is_none_or(|ts| snap.timestamp_ms >= ts)
                        {
                            summary.latitude = snap.latitude.or(summary.latitude);
                            summary.longitude = snap.longitude.or(summary.longitude);
                            summary.heading = snap.heading.or(summary.heading);
                            summary.speed = snap.speed_kmh.or(summary.speed);
                            summary.power = snap.power_kw.or(summary.power);
                            summary.battery_level = snap.soc.or(summary.battery_level);
                            summary.elevation = snap.elevation_m.or(summary.elevation);
                            summary.odometer = snap.odometer_km.or(summary.odometer);
                            summary.shift_state = snap.shift_state.clone().or(summary.shift_state);
                            summary.rated_battery_range_km = snap.rated_range_km.or(summary.rated_battery_range_km);
                            summary.est_battery_range_km = snap.est_range_km.or(summary.est_battery_range_km);
                            if let (Some(lat), Some(lon)) = (summary.latitude, summary.longitude) {
                                let gfs = app.geofences.read().await;
                                summary.geofence = match_geofence(&gfs, lat, lon).map(|g| g.name.clone());
                            }
                        }
                        pending_events.push(InputEvent::StreamFrame(snap));
                    }
                    StreamEvent::VehicleOffline => {
                        pending_events.push(InputEvent::StreamVehicleOffline);
                    }
                    StreamEvent::Stopped => {
                        stream_task = None;
                        pending_events.push(InputEvent::StreamStopped);
                    }
                    StreamEvent::Inactive => {
                        pending_events.push(InputEvent::StreamInactive);
                    }
                    StreamEvent::TokenAccepted => {
                        pending_events.push(InputEvent::StreamTokenAccepted);
                    }
                    StreamEvent::Error(err) => {
                        debug!(car_id = car.id, %err, "stream frame error");
                    }
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    CarActorCmd::SuspendLogging => pending_events.push(InputEvent::SuspendLogging),
                    CarActorCmd::ResumeLogging => pending_events.push(InputEvent::ResumeLogging),
                    CarActorCmd::UpdateSettings(new_settings) => {
                        let was_streaming = settings.use_streaming_api;
                        settings = new_settings;
                        if was_streaming && !settings.use_streaming_api {
                            stream_gen = stream_gen.wrapping_add(1);
                            stop_stream_handle(stream_task.take());
                            stream_account_id = None;
                            pending_events.push(InputEvent::StreamStopped);
                        } else if !was_streaming
                            && settings.use_streaming_api
                            && !app.config.disable_tesla_api
                            && stream_task.is_none()
                            && matches!(
                                machine_state.phase,
                                VehiclePhase::Online | VehiclePhase::Driving | VehiclePhase::Suspended
                            )
                            && let Some(binding) = app.car_bindings.read().await.get(&car.id).cloned()
                        {
                            spawn_stream_for_account(
                                binding.account_id,
                                &mut stream_gen,
                                &mut stream_task,
                                &mut stream_account_id,
                                &mut machine_state,
                                false,
                            );
                            machine_state.stream_active = true;
                            if machine_state.stream_heard_at_ms.is_none() {
                                machine_state.stream_heard_at_ms = Some(now_ms());
                            }
                        }
                    }
                    CarActorCmd::AccountUpdated => {
                        consecutive_401s = 0;
                        if !machine_state.healthy {
                            machine_state.healthy = true;
                            summary.healthy = true;
                        }
                        if stream_task.is_some() {
                            let new_binding = app.car_bindings.read().await.get(&car.id).cloned();
                            match new_binding {
                                Some(b)
                                    if stream_account_id != Some(b.account_id)
                                        || machine_state.stream_blind
                                            == Some(StreamBlindReason::TokensExpired) =>
                                {
                                    spawn_stream_for_account(
                                        b.account_id,
                                        &mut stream_gen,
                                        &mut stream_task,
                                        &mut stream_account_id,
                                        &mut machine_state,
                                        true,
                                    );
                                }
                                None => {
                                    stream_gen = stream_gen.wrapping_add(1);
                                    stop_stream_handle(stream_task.take());
                                    stream_account_id = None;
                                    pending_events.push(InputEvent::StreamStopped);
                                }
                                _ => {}
                            }
                        }
                        next_fetch_at = tokio::time::Instant::now();
                    }
                    CarActorCmd::Stop => {
                        flush_batcher_with_retry(&mut batcher, car.id, "actor_stop").await;
                        app.set_active_drives(car.id, Vec::new()).await;
                        app.set_active_charges(car.id, Vec::new()).await;
                        stop_stream_handle_wait(stream_task.take()).await;
                        break;
                    }
                }
            }
        }

        // Process event queue (including immediate internal follow-up events)
        let mut idx = 0;
        while idx < pending_events.len() {
            let ev = pending_events[idx].clone();
            idx += 1;

            let prev_phase = machine_state.phase;
            let prev_blind = machine_state.stream_blind;
            let was_stream_connected = matches!(&ev, InputEvent::StreamConnected);
            let was_stream_frame = matches!(&ev, InputEvent::StreamFrame(_));
            let was_token_accepted = matches!(&ev, InputEvent::StreamTokenAccepted);
            let (next_state, effects) = transition(machine_state, ev, now_ms(), &settings);
            machine_state = next_state;
            match (prev_blind, machine_state.stream_blind) {
                (None, Some(reason)) => {
                    info!(
                        car_id = car.id,
                        reason = reason.as_str(),
                        "Stream is blind, not relying on it"
                    );
                }
                (Some(_), None) if was_stream_frame => {
                    info!(car_id = car.id, "Stream delivers data again");
                }
                (Some(StreamBlindReason::Connection), None) if was_stream_connected => {
                    info!(car_id = car.id, "Stream connected again");
                }
                (Some(StreamBlindReason::TokensExpired), None) if was_token_accepted => {
                    info!(car_id = car.id, "Stream token accepted again");
                }
                _ => {}
            }
            summary.healthy = machine_state.healthy;
            if machine_state.phase != VehiclePhase::Start {
                let phase_changed = prev_phase != machine_state.phase;
                if phase_changed || !hydrated_consumed {
                    let target_ms = if !hydrated_consumed
                        && hydrated_state.as_deref() == Some(machine_state.phase.as_summary_str())
                    {
                        hydrated_since_ms.unwrap_or_else(|| Utc::now().timestamp_millis())
                    } else {
                        Utc::now().timestamp_millis()
                    };
                    hydrated_consumed = true;
                    hydrated_state = None;
                    summary.apply_state(&machine_state, target_ms);
                }
            }

            for eff in effects {
                match eff {
                    Effect::ScheduleFetch { after_ms } => {
                        let clamped_ms = after_ms.min(30 * 86_400_000);
                        next_fetch_at = tokio::time::Instant::now()
                            .checked_add(Duration::from_millis(clamped_ms))
                            .unwrap_or_else(tokio::time::Instant::now);
                    }
                    Effect::PollVehicleSummary => {
                        // Safety: NEVER calls vehicle_data!
                        if app.config.disable_tesla_api {
                            next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(86_400 * 365);
                            continue;
                        }
                        let binding = app.car_bindings.read().await.get(&car.id).cloned();
                        let Some(binding) = binding else {
                            next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(60);
                            continue;
                        };
                        match app.get_valid_access_token_for_account(binding.account_id, false).await {
                            Ok(tok) => {
                                let res = match app.owner_api.get_vehicle(&tok, binding.remote_eid).await {
                                    Err(ApiError::Unauthorized) => {
                                        match app.get_access_token_with_mode(binding.account_id, TokenRefreshMode::FailedToken(&tok)).await {
                                            Ok(rtok) => app.owner_api.get_vehicle(&rtok, binding.remote_eid).await,
                                            Err(e) => Err(e),
                                        }
                                    }
                                    other => other,
                                };
                                match res {
                                    Ok(v) => {
                                        consecutive_401s = 0;
                                        if let Some(ref name) = v.display_name {
                                            summary.display_name = Some(name.clone());
                                        }
                                        if v.in_service {
                                            pending_events.push(map_api_err(ApiError::VehicleInService));
                                        } else {
                                            pending_events.push(InputEvent::VehicleSummary {
                                                api_state: v.state,
                                                display_name: v.display_name,
                                            });
                                        }
                                    }
                                    Err(ApiError::Unauthorized) => {
                                        handle_account_unauthorized(
                                            &app,
                                            car.id,
                                            binding.account_id,
                                            "401 Unauthorized",
                                            &mut consecutive_401s,
                                            &mut next_fetch_at,
                                            &mut pending_events,
                                        )
                                        .await;
                                    }
                                    Err(e) => {
                                        pending_events.push(map_api_err(e));
                                    }
                                }
                            }
                            Err(ApiError::Unauthorized) => {
                                handle_account_unauthorized(
                                    &app,
                                    car.id,
                                    binding.account_id,
                                    "Token refresh failed (401)",
                                    &mut consecutive_401s,
                                    &mut next_fetch_at,
                                    &mut pending_events,
                                )
                                .await;
                            }
                            Err(_) => {
                                next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(60);
                            }
                        }
                    }
                    Effect::FetchVehicleData => {
                        if app.config.disable_tesla_api {
                            next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(86_400 * 365);
                            continue;
                        }
                        let binding = app.car_bindings.read().await.get(&car.id).cloned();
                        let Some(binding) = binding else {
                            next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(60);
                            continue;
                        };
                        match app.get_valid_access_token_for_account(binding.account_id, false).await {
                            Ok(tok) => {
                                let mut used_tok = tok.clone();
                                let mut res = app.owner_api.get_vehicle_data(&tok, binding.remote_eid).await;
                                if matches!(res, Err(ApiError::Unauthorized)) {
                                    match app.get_access_token_with_mode(binding.account_id, TokenRefreshMode::FailedToken(&tok)).await {
                                        Ok(rtok) => {
                                            used_tok = rtok.clone();
                                            res = app.owner_api.get_vehicle_data(&rtok, binding.remote_eid).await;
                                        }
                                        Err(e) => res = Err(e),
                                    }
                                }
                                match res {
                                    Ok(v) => {
                                        consecutive_401s = 0;
                                        if v.in_service {
                                            pending_events.push(map_api_err(ApiError::VehicleInService));
                                        } else if v.state != "online" {
                                            pending_events.push(InputEvent::VehicleSummary {
                                                api_state: v.state,
                                                display_name: v.display_name,
                                            });
                                        } else if v.drive_state.is_none()
                                            || v.charge_state.is_none()
                                            || v.climate_state.is_none()
                                            || v.vehicle_state.is_none()
                                        {
                                            warn!(car_id = car.id, "ignoring partial online vehicle_data without required telemetry blocks");
                                            pending_events.push(InputEvent::IncompleteVehicleData);
                                        } else {
                                            let mut snap = api_vehicle_to_snapshot(&v);
                                            snap.odometer_km = tm_core::types::sanitize_odometer_km(
                                                machine_state.last_odometer_km.or(summary.odometer),
                                                snap.odometer_km,
                                            );
                                            let now_wall_ms = Utc::now().timestamp_millis();
                                            if snap.drive.timestamp_ms.is_some_and(|ts| ts > now_wall_ms + 5 * 60_000) {
                                                warn!(car_id = car.id, "clamping corrupted future drive_state timestamp to wall clock");
                                                snap.drive.timestamp_ms = Some(now_wall_ms);
                                            }
                                            if snap.charge.timestamp_ms.is_some_and(|ts| ts > now_wall_ms + 5 * 60_000) {
                                                warn!(car_id = car.id, "clamping corrupted future charge_state timestamp to wall clock");
                                                snap.charge.timestamp_ms = Some(now_wall_ms);
                                            }
                                            if snap.timestamp_ms.is_some_and(|ts| ts > now_wall_ms + 5 * 60_000) {
                                                snap.timestamp_ms = Some(now_wall_ms);
                                            }
                                            summary.apply_vehicle_data(&snap);
                                            if let (Some(lat), Some(lon)) =
                                                (summary.latitude, summary.longitude)
                                            {
                                                let gfs = app.geofences.read().await;
                                                summary.geofence =
                                                    match_geofence(&gfs, lat, lon).map(|g| g.name.clone());
                                                if !settings.use_streaming_api
                                                    || !machine_state.is_stream_reliable()
                                                    || summary.elevation.is_none()
                                                {
                                                    summary.elevation = app.srtm.elevation_async(lat, lon).await;
                                                }
                                            }
                                            last_data = Some(snap.clone());
                                            pending_events.push(InputEvent::VehicleData(Box::new(snap)));
                                        }
                                    }
                                    Err(ApiError::VehicleUnavailable) => {
                                        match app.owner_api.get_vehicle(&used_tok, binding.remote_eid).await {
                                            Ok(v) => {
                                                consecutive_401s = 0;
                                                if v.in_service {
                                                    pending_events.push(map_api_err(ApiError::VehicleInService));
                                                } else {
                                                    pending_events.push(InputEvent::VehicleSummary {
                                                        api_state: v.state,
                                                        display_name: v.display_name,
                                                    });
                                                }
                                            }
                                            Err(ApiError::Unauthorized) => {
                                                handle_account_unauthorized(
                                                    &app,
                                                    car.id,
                                                    binding.account_id,
                                                    "401 Unauthorized",
                                                    &mut consecutive_401s,
                                                    &mut next_fetch_at,
                                                    &mut pending_events,
                                                )
                                                .await;
                                            }
                                            Err(e) => pending_events.push(map_api_err(e)),
                                        }
                                    }
                                    Err(ApiError::Unauthorized) => {
                                        handle_account_unauthorized(
                                            &app,
                                            car.id,
                                            binding.account_id,
                                            "401 Unauthorized",
                                            &mut consecutive_401s,
                                            &mut next_fetch_at,
                                            &mut pending_events,
                                        )
                                        .await;
                                    }
                                    Err(e) => {
                                        pending_events.push(map_api_err(e));
                                    }
                                }
                            }
                            Err(ApiError::Unauthorized) => {
                                handle_account_unauthorized(
                                    &app,
                                    car.id,
                                    binding.account_id,
                                    "Token refresh failed (401)",
                                    &mut consecutive_401s,
                                    &mut next_fetch_at,
                                    &mut pending_events,
                                )
                                .await;
                            }
                            Err(_) => {
                                next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(60);
                            }
                        }
                    }
                    Effect::ConnectStream => {
                        if !settings.use_streaming_api || app.config.disable_tesla_api {
                            machine_state.stream_active = false;
                            machine_state.stream_connected = false;
                            machine_state.stream_blind = None;
                            machine_state.stream_heard_at_ms = None;
                        } else if stream_task.is_none() {
                            if let Some(binding) = app.car_bindings.read().await.get(&car.id).cloned() {
                                spawn_stream_for_account(
                                    binding.account_id,
                                    &mut stream_gen,
                                    &mut stream_task,
                                    &mut stream_account_id,
                                    &mut machine_state,
                                    false,
                                );
                            } else {
                                machine_state.stream_active = false;
                                machine_state.stream_connected = false;
                                machine_state.stream_blind = None;
                                machine_state.stream_heard_at_ms = None;
                            }
                        }
                    }
                    Effect::DisconnectStream => {
                        stream_gen = stream_gen.wrapping_add(1);
                        stream_account_id = None;
                        stop_stream_handle(stream_task.take());
                        machine_state.stream_connected = false;
                    }
                    Effect::RecordDbState { status, ts_ms } => {
                        let db_st = match status {
                            tm_core::types::DbStateKind::Online => StateStatus::Online,
                            tm_core::types::DbStateKind::Asleep => StateStatus::Asleep,
                            tm_core::types::DbStateKind::Offline => StateStatus::Offline,
                        };
                        let dt = ts_ms_to_naive(ts_ms);
                        let _ = start_state(&app.pool, car.id, db_st, dt).await;
                        if matches!(db_st, StateStatus::Online | StateStatus::Asleep | StateStatus::Offline)
                            && machine_state.active_drive_id.is_none()
                            && machine_state.active_charging_id.is_none()
                            && parked_baseline_soc.is_none()
                            && let Some(soc) = summary.battery_level
                        {
                            parked_baseline_soc = Some((soc, dt));
                        }
                    }
                    Effect::StartDrive { ts_ms, initial_frame } => {
                        parked_baseline_soc = None;
                        let dt = ts_ms_to_naive(ts_ms);
                        let use_srtm = should_use_srtm(settings.use_streaming_api, &machine_state);
                        match start_drive(&app.pool, car.id, dt).await {
                            Ok(did) => {
                                info!(
                                    car_id = car.id,
                                    drive_id = did,
                                    source = if initial_frame.is_some() { "stream" } else { "rest" },
                                    "started drive"
                                );
                                machine_state.active_drive_id = Some(did);
                                if let Some(frame) = initial_frame {
                                    if let Some(pos) = build_stream_position(car.id, Some(did), &frame)
                                        && let Err(e) = batcher.enqueue(pos).await
                                    {
                                        warn!(car_id = car.id, drive_id = did, error = %e, "failed to enqueue initial stream drive position");
                                    }
                                } else if let Some(pos) =
                                    build_position(car.id, Some(did), last_data.as_ref(), &app.srtm, use_srtm).await
                                {
                                    if let Err(e) = batcher.enqueue(pos).await {
                                        warn!(car_id = car.id, drive_id = did, error = %e, "failed to enqueue initial drive position");
                                    }
                                } else if last_data.is_some() {
                                    warn!(car_id = car.id, drive_id = did, "skipping initial drive position: vehicle_data has no coordinates");
                                }
                            }
                            Err(e) => {
                                warn!(car_id = car.id, error = %e, "start_drive failed; reverting Driving phase to retry");
                                machine_state.phase = VehiclePhase::Online;
                                machine_state.active_drive_id = None;
                                summary.apply_state(&machine_state, Utc::now().timestamp_millis());
                                next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(5);
                            }
                        }
                    }
                    Effect::RecordPosition { drive_id } => {
                        let use_srtm = drive_id.is_none()
                            || should_use_srtm(settings.use_streaming_api, &machine_state);
                        if let Some(pos) =
                            build_position(car.id, drive_id, last_data.as_ref(), &app.srtm, use_srtm).await
                        {
                            if let Err(e) = batcher.enqueue(pos).await {
                                warn!(car_id = car.id, ?drive_id, error = %e, "failed to enqueue position");
                            }
                        } else if last_data.is_some() {
                            warn!(car_id = car.id, ?drive_id, "skipping position record: vehicle_data has no coordinates");
                        }
                    }
                    Effect::RecordStreamPosition { drive_id, frame } => {
                        if let Some(pos) = build_stream_position(car.id, drive_id, &frame)
                            && let Err(e) = batcher.enqueue(pos).await
                        {
                            warn!(car_id = car.id, ?drive_id, error = %e, "failed to enqueue stream position");
                        }
                    }
                    Effect::FlushPositions => {
                        match batcher.flush().await {
                            Ok(_) => {
                                batch_flush_failures = 0;
                                batch_flush_backoff_until = None;
                            }
                            Err(e) => {
                                let backoff_secs = bump_retry_backoff(
                                    &mut batch_flush_failures,
                                    &mut batch_flush_backoff_until,
                                );
                                warn!(car_id = car.id, error = %e, backoff_secs, "position batch flush failed; backing off");
                            }
                        }
                    }
                    Effect::CloseDrive { drive_id } => {
                        if let Err(e) = batcher.flush().await {
                            warn!(car_id = car.id, drive_id, error = %e, "flush before close_drive failed; queuing close retry");
                            if !pending_close_drives.contains(&drive_id) {
                                pending_close_drives.push_back(drive_id);
                            }
                        } else {
                            match close_drive(&app.pool, drive_id).await {
                                Ok(CloseDriveOutcome::Closed(d)) => {
                                    info!(car_id = car.id, drive_id, distance_km = ?d.distance, "closed drive");
                                    app.terrain_notify.notify_one();
                                    if let (Some(sp), Some(ep)) = (d.start_position_id, d.end_position_id) {
                                        let pool = app.pool.clone();
                                        let geo = Arc::clone(&app.geocoder);
                                        let push_app = Arc::clone(&app);
                                        let car_label = summary
                                            .display_name
                                            .clone()
                                            .or_else(|| car.name.clone())
                                            .unwrap_or_else(|| format!("Car #{}", car.id));
                                        let car_id_val = car.id;
                                        let dist_km_opt = d.distance;
                                        let dur_min_opt = d.duration_min;
                                        tokio::spawn(async move {
                                            let start_addr = lookup_pos_addr(&pool, &geo, sp).await;
                                            let end_addr = lookup_pos_addr(&pool, &geo, ep).await;
                                            let _ = update_drive_addresses(&pool, drive_id, start_addr, end_addr).await;
                                            let prefs = push_app.feature_prefs.read().await.clone();
                                            if prefs.web_push_enabled && prefs.push_on_drive_end {
                                                let dist_km = dist_km_opt.unwrap_or(0.0);
                                                let is_repark = prefs.repark_collapse_enabled
                                                    && dist_km <= prefs.repark_max_distance_km;
                                                if !is_repark {
                                                    let dur_min = dur_min_opt.unwrap_or(0);
                                                    let payload = crate::web_push::PushPayload {
                                                        title: format!("{car_label} · {dist_km:.1} km · {dur_min} min"),
                                                        body: format!("Drive #{drive_id} completed"),
                                                        url: "/#/dashboards/zm7wN6Zgz".to_owned(),
                                                        tag: format!("drive-{drive_id}"),
                                                    };
                                                    let _ = crate::web_push::send_push_to_all(
                                                        &push_app,
                                                        Some(car_id_val),
                                                        &payload,
                                                        false,
                                                    )
                                                    .await;
                                                }
                                            }
                                        });
                                    }
                                }
                                Ok(CloseDriveOutcome::Deleted) => {
                                    info!(car_id = car.id, drive_id, "deleted short or empty drive");
                                }
                                Err(e) => {
                                    warn!(car_id = car.id, drive_id, error = %e, "close_drive failed; queuing close retry");
                                    if !pending_close_drives.contains(&drive_id) {
                                        pending_close_drives.push_back(drive_id);
                                    }
                                }
                            }
                        }
                    }
                    Effect::StartCharging { ts_ms } => {
                        parked_baseline_soc = None;
                        last_charge_ts_ms = None;
                        if let Err(e) = batcher.flush().await {
                            warn!(car_id = car.id, error = %e, "pre-charge position batch flush failed");
                        }
                        let use_srtm = should_use_srtm(settings.use_streaming_api, &machine_state);
                        if let Some(pos) =
                            build_position(car.id, None, last_data.as_ref(), &app.srtm, use_srtm).await
                        {
                            let pos_lat = pos.latitude;
                            let pos_lon = pos.longitude;
                            if let Ok(pos_id) = batcher.insert_immediate(pos).await {
                                let lat_f = pos_lat.to_f64().unwrap_or(0.0);
                                let lon_f = pos_lon.to_f64().unwrap_or(0.0);
                                let gf_id = {
                                    let gfs = app.geofences.read().await;
                                    match_geofence(&gfs, lat_f, lon_f).map(|g| g.id)
                                };
                                let addr_id = app
                                    .geocoder
                                    .find_cached_address(&app.pool, pos_lat, pos_lon)
                                    .await;
                                let dt = ts_ms_to_naive(ts_ms);
                                if let Ok(cp) = start_charging_process(&app.pool, car.id, pos_id, dt, addr_id, gf_id).await {
                                    machine_state.active_charging_id = Some(cp.id);
                                    if addr_id.is_none() {
                                        spawn_charge_address_backfill(&app, cp.id, pos_lat, pos_lon);
                                    }
                                    if let Some(ref d) = last_data
                                        && let Some(nc) = build_charge(d)
                                    {
                                        let sample_ts = d.charge.timestamp_ms.or(d.timestamp_ms);
                                        if insert_charge(&app.pool, cp.id, &nc).await.is_ok() {
                                            last_charge_ts_ms = sample_ts;
                                        }
                                    }
                                }
                            }
                        }
                        if machine_state.active_charging_id.is_none() {
                            warn!(
                                car_id = car.id,
                                "StartCharging failed to create charging process; reverting phase to Online"
                            );
                            machine_state.phase = VehiclePhase::Online;
                            summary.apply_state(&machine_state, Utc::now().timestamp_millis());
                        }
                    }
                    Effect::RecordCharge { charging_id } => {
                        if let Some(ref d) = last_data
                            && let Some(nc) = build_charge(d)
                        {
                            let sample_ts = d.charge.timestamp_ms.or(d.timestamp_ms);
                            if (sample_ts.is_none() || sample_ts != last_charge_ts_ms)
                                && insert_charge(&app.pool, charging_id, &nc).await.is_ok()
                            {
                                last_charge_ts_ms = sample_ts;
                            }
                        }
                    }
                    Effect::CompleteCharging { charging_id } => {
                        if let Some(ref d) = last_data
                            && let Some(nc) = build_charge(d)
                        {
                            let sample_ts = d.charge.timestamp_ms.or(d.timestamp_ms);
                            if sample_ts.is_none() || sample_ts != last_charge_ts_ms {
                                let _ = insert_charge(&app.pool, charging_id, &nc).await;
                            }
                        }
                        last_charge_ts_ms = None;
                        match complete_charging_process(&app.pool, charging_id).await {
                            Ok(_) => {
                                finalize_completed_charge(&app, car.id, charging_id).await;
                            }
                            Err(e) => {
                                warn!(car_id = car.id, charging_id, error = %e, "complete_charging_process failed; queuing for retry");
                                if !pending_complete_charges.contains(&charging_id) {
                                    pending_complete_charges.push_back(charging_id);
                                }
                            }
                        }
                    }
                    Effect::RecordOfflineCharge {
                        start_snapshot,
                        end_snapshot,
                    } => {
                        let end_dt = ts_ms_to_naive(
                            end_snapshot.charge.timestamp_ms.or(end_snapshot.timestamp_ms),
                        );
                        parked_baseline_soc = end_snapshot.charge.battery_level.map(|s| (s, end_dt));
                        if let Err(e) = batcher.flush().await {
                            warn!(car_id = car.id, error = %e, "flush before RecordOfflineCharge failed; skipping offline charge write");
                            continue;
                        }
                        let start_dt = ts_ms_to_naive(
                            start_snapshot.charge.timestamp_ms.or(start_snapshot.timestamp_ms),
                        );
                        let pos_id_opt = if let Some(pos) = build_position(
                            car.id,
                            None,
                            Some(&start_snapshot),
                            &app.srtm,
                            true,
                        )
                        .await
                        {
                            batcher.insert_immediate(pos).await.ok()
                        } else {
                            None
                        };
                        let resolved_pos = if let Some(pid) = pos_id_opt {
                            Some((
                                pid,
                                start_snapshot.drive.latitude,
                                start_snapshot.drive.longitude,
                                start_dt,
                            ))
                        } else if let Ok(Some(lp)) = get_latest_position(&app.pool, car.id).await {
                            let lat_f = lp.latitude.to_f64();
                            let lon_f = lp.longitude.to_f64();
                            if start_dt <= lp.date {
                                Some((lp.id, lat_f, lon_f, start_dt))
                            } else if let Some(pos) = build_position_at(
                                car.id,
                                None,
                                lat_f,
                                lon_f,
                                start_dt,
                                &start_snapshot,
                                Some(&app.srtm),
                            )
                            .await
                            {
                                batcher
                                    .insert_immediate(pos)
                                    .await
                                    .ok()
                                    .map(|pid| (pid, lat_f, lon_f, start_dt))
                            } else {
                                Some((lp.id, lat_f, lon_f, start_dt))
                            }
                        } else {
                            None
                        };

                        if let Some((pos_id, lat_opt, lon_opt, pos_dt)) = resolved_pos {
                            let gf_id = match (lat_opt, lon_opt) {
                                (Some(lat), Some(lon)) => {
                                    let gfs = app.geofences.read().await;
                                    match_geofence(&gfs, lat, lon).map(|g| g.id)
                                }
                                _ => None,
                            };
                            let coords_dec = match (to_dec(lat_opt, 6), to_dec(lon_opt, 6)) {
                                (Some(la), Some(lo)) => Some((la, lo)),
                                _ => None,
                            };
                            let addr_id = match coords_dec {
                                Some((lat_d, lon_d)) => {
                                    app.geocoder
                                        .find_cached_address(&app.pool, lat_d, lon_d)
                                        .await
                                }
                                None => None,
                            };
                            if let Ok(cp) = start_charging_process(
                                &app.pool,
                                car.id,
                                pos_id,
                                pos_dt,
                                addr_id,
                                gf_id,
                            )
                            .await
                            {
                                if addr_id.is_none()
                                    && let Some((lat_d, lon_d)) = coords_dec
                                {
                                    spawn_charge_address_backfill(&app, cp.id, lat_d, lon_d);
                                }
                                let mut min_charge_dt = pos_dt;
                                if let Some(mut first_nc) = build_charge(&start_snapshot) {
                                    if first_nc.date < min_charge_dt {
                                        first_nc.date = min_charge_dt;
                                    }
                                    min_charge_dt = first_nc.date;
                                    let _ = insert_charge(&app.pool, cp.id, &first_nc).await;
                                }
                                if let Some(mut end_nc) = build_charge(&end_snapshot) {
                                    if end_nc.date < min_charge_dt {
                                        end_nc.date = min_charge_dt;
                                    }
                                    let _ = insert_charge(&app.pool, cp.id, &end_nc).await;
                                }
                                if let Ok(done) = complete_charging_process(&app.pool, cp.id).await {
                                    info!(
                                        car_id = car.id,
                                        added_kwh = ?done.charge_energy_added,
                                        "recorded inferred offline charging process"
                                    );
                                    finalize_completed_charge(&app, car.id, cp.id).await;
                                }
                            }
                        }
                    }
                    Effect::StartUpdate { ts_ms } => {
                        if let Ok(u) = start_update(&app.pool, car.id, ts_ms_to_naive(ts_ms)).await {
                            machine_state.active_update_id = Some(u.id);
                        }
                    }
                    Effect::FinishUpdate {
                        update_id,
                        version,
                        ts_ms,
                    } => {
                        let ver = version.unwrap_or_default();
                        if let Err(e) = finish_update(&app.pool, update_id, &ver, ts_ms_to_naive(ts_ms)).await {
                            warn!(car_id = car.id, update_id, error = %e, "finish_update failed");
                        }
                    }
                    Effect::CancelUpdate { update_id } => {
                        if let Err(e) = cancel_update(&app.pool, update_id).await {
                            warn!(car_id = car.id, update_id, error = %e, "cancel_update failed");
                        }
                    }
                    Effect::BroadcastSummary => {
                        if last_broadcast_summary.as_ref() != Some(&summary) {
                            last_broadcast_summary = Some(summary.clone());
                            app.summaries
                                .write()
                                .await
                                .insert(car.id, summary.clone());
                            if app.ws_tx.receiver_count() > 0
                                && let Ok(json) = serde_json::to_string(&summary)
                            {
                                let _ = app.ws_tx.send(Arc::<str>::from(json));
                            }
                            if let Some(ref tx) = app.mqtt_tx {
                                let _ = tx.try_send(summary.clone());
                            }
                        }
                        if matches!(
                            machine_state.phase,
                            VehiclePhase::Online
                                | VehiclePhase::Asleep
                                | VehiclePhase::Offline
                                | VehiclePhase::Suspended
                        ) && machine_state.active_drive_id.is_none()
                            && machine_state.active_charging_id.is_none()
                            && let Some(cur_soc) = summary.battery_level
                        {
                            let now_dt = Utc::now().naive_utc();
                            match parked_baseline_soc {
                                None => {
                                    parked_baseline_soc = Some((cur_soc, now_dt));
                                }
                                Some((base_soc, _)) if cur_soc > base_soc => {
                                    parked_baseline_soc = Some((cur_soc, now_dt));
                                }
                                Some((base_soc, base_dt)) => {
                                    let drop_pct = (base_soc - cur_soc) as f64;
                                    let should_push = drop_pct > 0.0 && {
                                        let prefs = app.feature_prefs.read().await;
                                        prefs.web_push_enabled
                                            && prefs.push_on_parking_drain
                                            && drop_pct >= prefs.push_parking_drain_pct
                                    };
                                    if should_push {
                                        let dedup_key = format!(
                                            "drain:{}:{}",
                                            car.id,
                                            base_dt.and_utc().timestamp()
                                        );
                                        if tm_db::extensions::claim_push_dedup(&app.pool, &dedup_key)
                                            .await
                                            .unwrap_or(false)
                                        {
                                            let car_label = summary
                                                .display_name
                                                .clone()
                                                .or_else(|| car.name.clone())
                                                .unwrap_or_else(|| format!("Car #{}", car.id));
                                            let payload = crate::web_push::PushPayload {
                                                title: format!("{car_label} · -{drop_pct:.0}% parked"),
                                                body: format!("Battery dropped from {base_soc}% to {cur_soc}%"),
                                                url: "/#/dashboards/zhHx2Fggk".to_owned(),
                                                tag: format!("drain-{}", car.id),
                                            };
                                            let push_app = Arc::clone(&app);
                                            let cid = car.id;
                                            tokio::spawn(async move {
                                                let _ = crate::web_push::send_push_to_all(
                                                    &push_app,
                                                    Some(cid),
                                                    &payload,
                                                    false,
                                                )
                                                .await;
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Sync all active + pending-close drive/charge IDs so maintenance never touches them
        let mut next_drive_ids = Vec::with_capacity(1 + pending_close_drives.len());
        if let Some(did) = machine_state.active_drive_id {
            next_drive_ids.push(did);
        }
        for &did in &pending_close_drives {
            if !next_drive_ids.contains(&did) {
                next_drive_ids.push(did);
            }
        }
        if next_drive_ids != synced_drive_ids {
            app.set_active_drives(car.id, next_drive_ids.clone()).await;
            synced_drive_ids = next_drive_ids;
        }
        let mut next_charge_ids = Vec::with_capacity(1 + pending_complete_charges.len());
        if let Some(cid) = machine_state.active_charging_id {
            next_charge_ids.push(cid);
        }
        for &cid in &pending_complete_charges {
            if !next_charge_ids.contains(&cid) {
                next_charge_ids.push(cid);
            }
        }
        if next_charge_ids != synced_charge_ids {
            app.set_active_charges(car.id, next_charge_ids.clone()).await;
            synced_charge_ids = next_charge_ids;
        }

        // Stop polling immediately if unauthorized fused `healthy = false`
        if !machine_state.healthy {
            next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(86_400 * 365);
        }
    }
}

fn spawn_charge_address_backfill(
    app: &Arc<AppState>,
    cp_id: i32,
    lat_d: rust_decimal::Decimal,
    lon_d: rust_decimal::Decimal,
) {
    let app_bg = Arc::clone(app);
    tokio::spawn(async move {
        if let Some(resolved_id) = app_bg
            .geocoder
            .find_or_lookup_address(&app_bg.pool, lat_d, lon_d, "en")
            .await
        {
            let _ = sqlx::query(
                "UPDATE public.charging_processes SET address_id = $1 WHERE id = $2 AND address_id IS NULL",
            )
            .bind(resolved_id)
            .bind(cp_id)
            .execute(&app_bg.pool)
            .await;
            app_bg
                .grafana
                .cache
                .invalidate_domain(crate::grafana_store::CacheDomain::Charges)
                .await;
        }
    });
}

async fn sleep_or_stop(stop_rx: &mut watch::Receiver<bool>, secs: u64) -> bool {
    if *stop_rx.borrow() {
        return true;
    }
    let sleep = tokio::time::sleep(Duration::from_secs(secs));
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    return true;
                }
            }
            () = &mut sleep => return false,
        }
    }
}

async fn run_stream_supervisor(
    app: Arc<AppState>,
    car_id: i16,
    account_id: i32,
    tag: String,
    stream_gen: u64,
    tx: mpsc::Sender<(u64, StreamEvent)>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut failed_token: Option<String> = None;
    let mut had_any_data = false;
    let mut consecutive_failures: u32 = 0;
    let mut consecutive_timeouts: u32 = 0;
    let mut consecutive_token_expiries: u32 = 0;
    let mut consecutive_stream_401s: u8 = 0;
    let (inner_tx, mut inner_rx) = mpsc::channel::<StreamEvent>(64);
    let fwd_tx = tx.clone();
    let fwd_handle = tokio::spawn(async move {
        while let Some(ev) = inner_rx.recv().await {
            if fwd_tx.send((stream_gen, ev)).await.is_err() {
                break;
            }
        }
    });

    loop {
        if tx.is_closed() || *stop_rx.borrow() {
            break;
        }
        let refresh_mode = match failed_token.as_deref() {
            Some(ft) => TokenRefreshMode::FailedToken(ft),
            None => TokenRefreshMode::Normal,
        };
        let tok = match app
            .get_access_token_with_mode(account_id, refresh_mode)
            .await
        {
            Ok(t) => {
                consecutive_stream_401s = 0;
                t
            }
            Err(ApiError::Unauthorized) => {
                let _ = inner_tx
                    .send(StreamEvent::Blind(StreamBlindKind::TokensExpired))
                    .await;
                consecutive_stream_401s = consecutive_stream_401s.saturating_add(1);
                if consecutive_stream_401s >= 5 {
                    app.mark_account_auth_failed(
                        account_id,
                        "401 Unauthorized (streaming, 5 consecutive failures)",
                    )
                    .await;
                    break;
                }
                let backoff = (5u64 << consecutive_stream_401s.min(4)).min(60);
                warn!(
                    car_id,
                    attempt = consecutive_stream_401s,
                    backoff_sec = backoff,
                    "stream token unauthorized; backing off before retry"
                );
                if sleep_or_stop(&mut stop_rx, backoff).await {
                    break;
                }
                continue;
            }
            Err(e) => {
                let _ = inner_tx
                    .send(StreamEvent::Blind(StreamBlindKind::Connection))
                    .await;
                consecutive_failures += 1;
                let backoff = (1u64 << consecutive_failures.min(5)).min(30);
                warn!(
                    car_id,
                    error = %e,
                    backoff_sec = backoff,
                    "stream token fetch failed"
                );
                if sleep_or_stop(&mut stop_rx, backoff).await {
                    break;
                }
                continue;
            }
        };
        failed_token = None;
        let used_tok = tok.clone();
        let stream_url = stream_url_for_token(&tok);
        let init_timeout = if consecutive_timeouts == 0 {
            10
        } else {
            (10u64 + (1u64 << consecutive_timeouts.min(5))).min(30)
        };

        match run_stream_session(
            stream_url,
            tok,
            tag.clone(),
            inner_tx.clone(),
            stop_rx.clone(),
            init_timeout,
        )
        .await
        {
            Ok(StreamSessionEnd::Closed) => break,
            Ok(StreamSessionEnd::TooManyDisconnects) => {
                consecutive_failures = 0;
                consecutive_timeouts = 0;
                if sleep_or_stop(&mut stop_rx, 5).await {
                    break;
                }
            }
            Ok(StreamSessionEnd::TokenExpired) => {
                consecutive_token_expiries = consecutive_token_expiries.saturating_add(1);
                failed_token = Some(used_tok);
                // Exponential backoff prevents infinite 1s OAuth hammering if WS persistently rejects tokens
                let backoff = match consecutive_token_expiries {
                    1 => 2,
                    2 => 10,
                    3 => 30,
                    4 => 120,
                    _ => 300,
                };
                warn!(
                    car_id,
                    consecutive_token_expiries,
                    backoff_sec = backoff,
                    "streaming token rejected; scheduling singleflight refresh with backoff"
                );
                if sleep_or_stop(&mut stop_rx, backoff).await {
                    break;
                }
            }
            Ok(StreamSessionEnd::Timeout {
                had_data,
                active_motion,
                token_accepted,
            }) => {
                consecutive_failures = 0;
                if had_data {
                    had_any_data = true;
                }
                if had_data || token_accepted {
                    consecutive_token_expiries = 0;
                }
                if had_data && !active_motion {
                    consecutive_timeouts = 0;
                } else {
                    consecutive_timeouts = consecutive_timeouts.saturating_add(1);
                    if !active_motion && had_any_data && consecutive_timeouts % 10 == 5 {
                        let _ = inner_tx.send(StreamEvent::Inactive).await;
                    }
                }
                let wait = if !active_motion && !had_data && consecutive_timeouts >= 4 {
                    15
                } else {
                    1
                };
                if sleep_or_stop(&mut stop_rx, wait).await {
                    break;
                }
            }
            Ok(StreamSessionEnd::Reconnect { reason, had_data }) => {
                debug!(car_id, %reason, had_data, "reconnecting tesla stream");
                if had_data {
                    had_any_data = true;
                    consecutive_timeouts = 0;
                    consecutive_failures = 0;
                    consecutive_token_expiries = 0;
                } else {
                    consecutive_failures += 1;
                }
                let backoff = if had_data {
                    1
                } else {
                    (1u64 << consecutive_failures.min(4)).min(15)
                };
                if sleep_or_stop(&mut stop_rx, backoff).await {
                    break;
                }
            }
            Err(e) => {
                let _ = inner_tx
                    .send(StreamEvent::Blind(StreamBlindKind::Connection))
                    .await;
                consecutive_timeouts = 0;
                consecutive_failures += 1;
                let backoff = (1u64 << consecutive_failures.min(5)).min(30);
                warn!(
                    car_id,
                    error = %e,
                    backoff_sec = backoff,
                    "tesla stream connect error"
                );
                if sleep_or_stop(&mut stop_rx, backoff).await {
                    break;
                }
            }
        }
    }
    let _ = inner_tx.send(StreamEvent::Stopped).await;
    drop(inner_tx);
    let _ = fwd_handle.await;
}

fn bump_retry_backoff(
    failures: &mut u32,
    backoff_until: &mut Option<tokio::time::Instant>,
) -> u64 {
    *failures = failures.saturating_add(1);
    let secs = (2u64 << failures.saturating_sub(1).min(4)).min(30);
    *backoff_until = Some(tokio::time::Instant::now() + Duration::from_secs(secs));
    secs
}

async fn handle_account_unauthorized(
    app: &AppState,
    car_id: i16,
    account_id: i32,
    reason: &str,
    consecutive_401s: &mut u8,
    next_fetch_at: &mut tokio::time::Instant,
    pending_events: &mut Vec<InputEvent>,
) {
    *consecutive_401s = consecutive_401s.saturating_add(1);
    if *consecutive_401s >= 5 {
        app.mark_account_auth_failed(account_id, reason).await;
        let switched = app
            .car_bindings
            .read()
            .await
            .get(&car_id)
            .is_some_and(|b| b.account_id != account_id);
        if switched {
            *consecutive_401s = 0;
            *next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(1);
        } else {
            pending_events.push(map_api_err(ApiError::Unauthorized));
        }
    } else {
        *next_fetch_at = tokio::time::Instant::now() + Duration::from_secs(30);
    }
}

async fn lookup_pos_addr(pool: &PgPool, geo: &OsmGeocoder, pos_id: i32) -> Option<i32> {
    let coords: Option<(Decimal, Decimal)> =
        sqlx::query_as("SELECT latitude, longitude FROM public.positions WHERE id = $1")
            .bind(pos_id)
            .fetch_optional(pool)
            .await
            .ok()?;
    let (lat, lon) = coords?;
    geo.find_or_lookup_address(pool, lat, lon, "en").await
}

async fn finalize_completed_charge(app: &AppState, car_id: i16, charging_id: i32) {
    if let Err(e) =
        tm_db::tariffs::apply_tou_cost_for_charge_in_tz(&app.pool, charging_id, &app.config.tz)
            .await
    {
        warn!(car_id, charging_id, error = %e, "apply_tou_cost_for_charge_in_tz failed");
    }
    if let Err(e) = recalculate_efficiency(&app.pool, car_id).await {
        warn!(car_id, error = %e, "recalculate_efficiency failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tm_db::NewPosition;

    #[tokio::test]
    async fn health_check_detects_panicked_vehicle_actor() {
        let mut handles: HashMap<i16, JoinHandle<()>> = HashMap::new();
        handles.insert(1, tokio::spawn(std::future::pending::<()>()));
        assert!(!any_actor_finished(&handles));
        let dead = tokio::spawn(async { panic!("simulated actor panic") });
        while !dead.is_finished() {
            tokio::task::yield_now().await;
        }
        handles.insert(2, dead);
        assert!(any_actor_finished(&handles));
        for h in handles.values() {
            h.abort();
        }
    }

    #[tokio::test]
    async fn late_shutdown_subscriber_still_observes_shutdown() {
        let (tx, _keep) = watch::channel(false);
        tx.send(true).unwrap();
        let mut plain = tx.subscribe();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), plain.changed()).await.is_err(),
            "plain subscribe() hides an already-sent shutdown"
        );
        let mut rx = subscribe_shutdown(&tx);
        tokio::time::timeout(Duration::from_millis(200), rx.changed())
            .await
            .expect("late subscriber must wake immediately")
            .unwrap();
        assert!(*rx.borrow());

        let (tx2, _keep2) = watch::channel(false);
        let mut idle = subscribe_shutdown(&tx2);
        assert!(tokio::time::timeout(Duration::from_millis(20), idle.changed()).await.is_err());
    }

    #[test]
    fn reconcile_backoff_sequence_doubles_and_caps_at_1800() {
        assert_eq!(reconcile_backoff_secs(0), 1800);
        assert_eq!(reconcile_backoff_secs(1), 30);
        assert_eq!(reconcile_backoff_secs(2), 60);
        assert_eq!(reconcile_backoff_secs(3), 120);
        assert_eq!(reconcile_backoff_secs(6), 960);
        assert_eq!(reconcile_backoff_secs(7), 1800);
        assert_eq!(reconcile_backoff_secs(20), 1800);
    }

    #[test]
    fn retry_backoff_doubles_from_2s_to_30s_cap() {
        let mut f = 0u32;
        let mut until = None;
        assert_eq!(bump_retry_backoff(&mut f, &mut until), 2);
        assert_eq!(bump_retry_backoff(&mut f, &mut until), 4);
        assert_eq!(bump_retry_backoff(&mut f, &mut until), 8);
        assert_eq!(bump_retry_backoff(&mut f, &mut until), 16);
        assert_eq!(bump_retry_backoff(&mut f, &mut until), 30);
        assert_eq!(bump_retry_backoff(&mut f, &mut until), 30);
        assert!(until.is_some());
    }

    fn test_app_state(pool: sqlx::PgPool) -> Arc<AppState> {
        use clap::Parser;
        let cfg = AppConfig::parse_from(["teslamate-rs"]);
        let http = reqwest::Client::new();
        let owner_api = OwnerApiClient::new(http.clone(), None);
        let geocoder = Arc::new(tm_io::OsmGeocoder::new(http.clone()));
        let srtm = tm_io::SrtmReader::new(None);
        let (shutdown_tx, _) = watch::channel(false);
        let (ws_tx, _) = tokio::sync::broadcast::channel::<Arc<str>>(8);
        let (mqtt_units_tx, _) = watch::channel(("km".to_owned(), "C".to_owned(), "bar".to_owned()));
        Arc::new(AppState {
            config: cfg,
            pool: pool.clone(),
            analytics_pool: pool.clone(),
            vault: None,
            http,
            owner_api,
            geocoder,
            srtm,
            terrain_notify: Arc::new(tokio::sync::Notify::new()),
            geofences: Arc::new(RwLock::new(Vec::new())),
            summaries: Arc::new(RwLock::new(HashMap::new())),
            ws_tx,
            mqtt_tx: None,
            mqtt_units_tx,
            mqtt_status: Arc::new(tm_io::MqttStatus::disabled("localhost".to_owned(), 1883, false)),
            car_cmds: Arc::new(RwLock::new(HashMap::new())),
            account_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            token_cache: Arc::new(RwLock::new(HashMap::new())),
            failed_accounts: Arc::new(RwLock::new(HashSet::new())),
            car_bindings: Arc::new(RwLock::new(HashMap::from([(
                1,
                CarBinding {
                    account_id: 1,
                    remote_eid: 12345,
                },
            )]))),
            actor_handles: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            active_drives: Arc::new(RwLock::new(HashMap::new())),
            active_charges: Arc::new(RwLock::new(HashMap::new())),
            shutdown_tx,
            import_running: Arc::new(AtomicBool::new(false)),
            import_message: Arc::new(RwLock::new(None)),
            backup_running: Arc::new(AtomicBool::new(false)),
            backup_message: Arc::new(RwLock::new(None)),
            cloud_running: Arc::new(AtomicBool::new(false)),
            cloud_config_lock: Arc::new(tokio::sync::Mutex::new(())),
            cloud_progress: Arc::new(RwLock::new(CloudBackupProgress::default())),
            grafana: Arc::new(GrafanaStore::load(None)),
            feature_prefs: Arc::new(RwLock::new(tm_db::extensions::FeaturePrefs::default())),
            pair_limiter: Arc::new(tokio::sync::Mutex::new(
                crate::device_auth::PairingRateLimiter::default(),
            )),
            verified_tokens: crate::device_auth::VerifiedTokenCache::default(),
            weather_inflight: std::sync::Mutex::new(HashMap::new()),
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
            ws_semaphore: Arc::new(tokio::sync::Semaphore::new(64)),
            auth_revocation_tx: watch::channel(0u64).0,
        })
    }

    #[tokio::test]
    async fn stopping_an_actor_does_not_hold_shared_locks_while_waiting() {
        use sqlx::postgres::PgPoolOptions;

        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://postgres@127.0.0.1:1/nonexistent")
            .expect("lazy pool");
        let app = test_app_state(pool);
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(CarActorCmd::AccountUpdated).unwrap(); // actor queue full
        app.car_cmds.write().await.insert(7, tx);
        app.actor_handles.lock().await.insert(
            7,
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                while let Some(cmd) = rx.recv().await {
                    if matches!(cmd, CarActorCmd::Stop) {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }),
        );

        let stopper = {
            let app = Arc::clone(&app);
            tokio::spawn(async move { app.stop_actor(7).await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), app.car_cmds.read()).await.is_ok(),
            "car_cmds must stay readable while Stop waits on a full actor queue"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), app.actor_handles.lock()).await.is_ok(),
            "actor_handles must stay lockable while the actor finishes"
        );
        stopper.await.unwrap();
        assert!(app.car_cmds.read().await.is_empty());
        assert!(app.actor_handles.lock().await.is_empty());
    }

    #[tokio::test]
    async fn db_failure_preserves_car_cmds_bindings_and_batcher_queue() {
        use rust_decimal::Decimal;
        use sqlx::postgres::PgPoolOptions;
        use tokio::sync::mpsc::error::TryRecvError;

        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://postgres@127.0.0.1:1/nonexistent")
            .expect("lazy pool");
        pool.close().await;

        let app = test_app_state(pool.clone());

        let (tx, mut rx) = mpsc::channel(4);
        app.car_cmds.write().await.insert(1, tx);

        assert!(app.try_recompute_car_bindings().await.is_err());
        assert!(app.try_reconcile_vehicles(false).await.is_err());
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(app.car_cmds.read().await.contains_key(&1));
        assert!(app.car_bindings.read().await.contains_key(&1));

        let mut batcher = PositionBatcher::new(pool);
        batcher
            .enqueue(NewPosition {
                car_id: 1,
                drive_id: None,
                date: Utc::now().naive_utc(),
                latitude: Decimal::new(3123, 2),
                longitude: Decimal::new(12147, 2),
                speed: None,
                power: None,
                odometer: None,
                ideal_battery_range_km: None,
                rated_battery_range_km: None,
                battery_level: None,
                usable_battery_level: None,
                outside_temp: None,
                inside_temp: None,
                elevation: None,
                fan_status: None,
                driver_temp_setting: None,
                passenger_temp_setting: None,
                is_climate_on: None,
                is_rear_defroster_on: None,
                is_front_defroster_on: None,
                battery_heater: None,
                battery_heater_on: None,
                battery_heater_no_power: None,
                est_battery_range_km: None,
                tpms_pressure_fl: None,
                tpms_pressure_fr: None,
                tpms_pressure_rl: None,
                tpms_pressure_rr: None,
            })
            .await
            .unwrap();
        assert!(batcher.flush().await.is_err());
        assert_eq!(batcher.pending_len(), 1);
    }
}
