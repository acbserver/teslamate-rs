//! Singleflight OAuth token lifecycle manager & zero-loss rotated `refresh_token`
//! persistence extracted from `actor.rs`.
//!
//! Guarantees:
//! 1. **Singleflight rotation**: Concurrent 401/expired-token handlers pass
//!    `TokenRefreshMode::FailedToken(failed_access)` so only the first task rotates
//!    Tesla's single-use `refresh_token`; waiting tasks reuse the newly rotated token.
//! 2. **Strict table routing & DB retry**: Transient PostgreSQL errors never misroute
//!    multi-account tokens into legacy `private.tokens` or silently drop rotated tokens.
//! 3. **Zero-wear encrypted emergency journal**: Only if PostgreSQL fails all retries
//!    after Tesla has already rotated a single-use `refresh_token`, writes a `0o600`
//!    Cloak-encrypted recovery journal to `backup_dir`/`import_dir` and replays it on recovery.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use tm_crypto_api::oauth::{jwt_expiry_unix, refresh_access_token_with_region, token_region};
use tm_crypto_api::{ApiError, Vault};
use tm_db::accounts::{
    get_account, get_primary_account, update_account_sync_status, update_account_tokens,
};
use tm_db::queries::{get_tokens, upsert_tokens};

use crate::actor::{AppState, CachedTokenPair};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenRefreshMode<'a> {
    /// Use cached/DB access token unless missing or expiring within 120s.
    Normal,
    /// Refresh only if the active access token still equals the token that failed with 401/expired.
    FailedToken(&'a str),
    /// Unconditionally rotate via Tesla OAuth (explicit manual `/api/accounts/{id}/refresh`).
    Force,
}

#[derive(Serialize, Deserialize)]
struct EmergencyTokenJournal {
    account_id: i32,
    is_legacy: bool,
    region: String,
    access: String,
    refresh: String,
    saved_at_unix: i64,
}

pub fn should_rotate_token(
    mode: TokenRefreshMode<'_>,
    current_access: &str,
    exp_unix: Option<i64>,
    now_unix: i64,
) -> bool {
    if current_access.is_empty() {
        return true;
    }
    match mode {
        TokenRefreshMode::Force => true,
        TokenRefreshMode::FailedToken(failed) => {
            if current_access == failed {
                true
            } else {
                // Another task already rotated `failed` -> `current_access` while we waited on the lock!
                exp_unix.is_some_and(|exp| exp <= now_unix + 60)
            }
        }
        TokenRefreshMode::Normal => exp_unix.is_some_and(|exp| exp <= now_unix + 120),
    }
}

fn write_encrypted_journal_file(path: &Path, enc: &[u8]) -> Result<PathBuf, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    static JOURNAL_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = JOURNAL_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(".rotated_token.enc");
    let tmp = path.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        if let Err(e) = f.write_all(enc).and_then(|()| f.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
    }
    #[cfg(not(unix))]
    if let Err(e) = fs::write(&tmp, enc) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(dir_f) = fs::File::open(parent)
    {
        let _ = dir_f.sync_all();
    }
    Ok(path.to_path_buf())
}

/// Runs `fut` on its own task so that dropping the caller's future cannot interrupt it.
/// `guard` is released only after `fut` has finished.
async fn run_to_completion<T, G>(
    guard: G,
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    G: Send + 'static,
{
    tokio::spawn(async move {
        let out = fut.await;
        drop(guard);
        out
    })
    .await
}

struct RotationCtx {
    http: reqwest::Client,
    pool: sqlx::PgPool,
    vault: Vault,
    token_cache: std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<i32, CachedTokenPair>>>,
    failed_accounts: std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<i32>>>,
    journal_path: Option<PathBuf>,
    account_id: i32,
    is_legacy_account: bool,
    pair: CachedTokenPair,
    now: i64,
}

fn remove_journal_file(path: Option<PathBuf>) {
    if let Some(jpath) = path {
        tokio::task::spawn_blocking(move || {
            let _ = fs::remove_file(jpath);
        });
    }
}

async fn write_emergency_journal_to(
    path: Option<PathBuf>,
    vault: &Vault,
    entry: &EmergencyTokenJournal,
) -> Result<PathBuf, String> {
    let path = path
        .ok_or_else(|| "neither BACKUP_DIR nor IMPORT_DIR configured for emergency journal".to_owned())?;
    let json = serde_json::to_string(entry).map_err(|e| e.to_string())?;
    let enc = vault.encrypt(&json).map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || write_encrypted_journal_file(&path, &enc))
        .await
        .map_err(|e| format!("emergency journal task join error: {e}"))?
}

async fn rotate_and_persist(ctx: RotationCtx) -> Result<String, ApiError> {
    let RotationCtx {
        http,
        pool,
        vault,
        token_cache,
        failed_accounts,
        journal_path,
        account_id,
        is_legacy_account,
        pair,
        now,
    } = ctx;
    let refreshed = refresh_access_token_with_region(
        &http,
        &pair.refresh,
        Some(&pair.access),
        Some(&pair.region),
    )
    .await?;
    let region = token_region(&refreshed.access_token, &refreshed.refresh_token).to_owned();
    let enc_acc = vault.encrypt(&refreshed.access_token)?;
    let enc_ref = vault.encrypt(&refreshed.refresh_token)?;

    // Update in-memory cache immediately so live actors keep working even if DB persistence retries
    let pair = CachedTokenPair {
        exp_unix: jwt_expiry_unix(&refreshed.access_token),
        access: refreshed.access_token.clone(),
        refresh: refreshed.refresh_token.clone(),
        region: region.clone(),
        auth_failed: false,
    };
    token_cache.write().await.insert(account_id, pair.clone());
    failed_accounts.write().await.remove(&account_id);

    // Persist rotated single-use refresh_token with 3 bounded retries
    let mut last_db_err: Option<String> = None;
    for delay_ms in [0u64, 150, 500] {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let res: Result<(), tm_db::DbError> = if is_legacy_account {
            upsert_tokens(&pool, &enc_acc, &enc_ref).await.map(|_| ())
        } else {
            update_account_tokens(&pool, account_id, &region, &enc_acc, &enc_ref).await.map(|_| ())
        };
        match res {
            Ok(()) => {
                last_db_err = None;
                if !is_legacy_account {
                    let _ = update_account_sync_status(&pool, account_id, false, None).await;
                }
                remove_journal_file(journal_path.clone());
                break;
            }
            Err(e) => {
                last_db_err = Some(e.to_string());
                warn!(
                    account_id,
                    attempt_delay_ms = delay_ms,
                    error = %e,
                    "retrying rotated OAuth refresh_token DB persistence"
                );
            }
        }
    }

    if let Some(err_msg) = last_db_err {
        let journal = EmergencyTokenJournal {
            account_id,
            is_legacy: is_legacy_account,
            region,
            access: refreshed.access_token.clone(),
            refresh: refreshed.refresh_token,
            saved_at_unix: now,
        };
        match write_emergency_journal_to(journal_path, &vault, &journal).await {
            Ok(path) => {
                error!(
                    account_id,
                    db_error = %err_msg,
                    journal = %path.display(),
                    "PostgreSQL unavailable after Tesla token rotation; saved encrypted recovery journal"
                );
            }
            Err(je) => {
                error!(
                    account_id,
                    db_error = %err_msg,
                    journal_error = %je,
                    "CRITICAL: failed to persist rotated Tesla refresh_token to DB or emergency journal"
                );
            }
        }
    }

    Ok(pair.access)
}

impl AppState {
    fn emergency_journal_dir(&self) -> Option<&Path> {
        self.config
            .backup_dir
            .as_deref()
            .or(self.config.import_dir.as_deref())
    }

    fn emergency_journal_path(&self, account_id: i32) -> Option<PathBuf> {
        self.emergency_journal_dir()
            .map(|d| d.join(format!(".rotated_token_acct_{account_id}.enc")))
    }

    pub(crate) fn remove_emergency_journal(&self, account_id: i32) {
        remove_journal_file(self.emergency_journal_path(account_id));
    }

    async fn try_replay_emergency_journal_unlocked(&self, account_id: i32) -> Option<CachedTokenPair> {
        let vault = self.vault.as_ref()?;
        let path = self.emergency_journal_path(account_id)?;
        let p_read = path.clone();
        let raw = tokio::task::spawn_blocking(move || -> Option<Vec<u8>> {
            if !p_read.is_file() {
                return None;
            }
            fs::read(&p_read).ok()
        })
        .await
        .ok()??;
        let json_str = vault.decrypt(&raw).ok()?;
        let entry: EmergencyTokenJournal = serde_json::from_str(&json_str).ok()?;
        // Verify account still exists, is enabled, and DB row is not newer before replaying!
        if !entry.is_legacy && account_id > 0 {
            match get_account(&self.pool, account_id).await {
                Ok(Some(acc_row)) => {
                    if !acc_row.enabled {
                        self.remove_emergency_journal(account_id);
                        info!(account_id, "discarded emergency OAuth token journal for disabled account");
                        return None;
                    }
                    if acc_row.updated_at.and_utc().timestamp() > entry.saved_at_unix {
                        self.remove_emergency_journal(account_id);
                        info!(account_id, "discarded stale emergency OAuth token journal older than DB row");
                        return None;
                    }
                }
                Ok(None) => {
                    self.remove_emergency_journal(account_id);
                    info!(account_id, "discarded emergency OAuth token journal for deleted account");
                    return None;
                }
                Err(_) => {
                    // Transient DB failure: leave the journal intact on disk for retry.
                    return None;
                }
            }
        }
        let enc_acc = vault.encrypt(&entry.access).ok()?;
        let enc_ref = vault.encrypt(&entry.refresh).ok()?;

        let persisted = if entry.is_legacy {
            upsert_tokens(&self.pool, &enc_acc, &enc_ref).await.is_ok()
        } else {
            update_account_tokens(&self.pool, account_id, &entry.region, &enc_acc, &enc_ref)
                .await
                .is_ok()
        };
        if persisted {
            self.remove_emergency_journal(account_id);
            info!(account_id, "replayed rotated OAuth token from emergency encrypted journal into PostgreSQL");
        }
        Some(CachedTokenPair {
            exp_unix: jwt_expiry_unix(&entry.access),
            access: entry.access,
            refresh: entry.refresh,
            region: entry.region,
            auth_failed: false,
        })
    }

    pub fn decrypt_account_row(&self, acc_row: &tm_db::types::AccountRow) -> Option<CachedTokenPair> {
        let vault = self.vault.as_ref()?;
        let access = acc_row
            .access
            .as_deref()
            .and_then(|b| vault.decrypt(b).ok())
            .unwrap_or_default();
        let refresh = acc_row
            .refresh
            .as_deref()
            .and_then(|b| vault.decrypt(b).ok())
            .unwrap_or_default();
        if refresh.is_empty() && access.is_empty() {
            return None;
        }
        let region = if acc_row.region == "cn" || token_region(&access, &refresh) == "cn" {
            "cn".to_owned()
        } else {
            "global".to_owned()
        };
        let exp_unix = jwt_expiry_unix(&access);
        Some(CachedTokenPair {
            access,
            refresh,
            region,
            exp_unix,
            auth_failed: false,
        })
    }

    pub fn decrypt_legacy_token_row(
        &self,
        row: &tm_db::types::TokenRow,
    ) -> Option<(String, String)> {
        let vault = self.vault.as_ref()?;
        let access = row
            .access
            .as_deref()
            .and_then(|b| vault.decrypt(b).ok())
            .unwrap_or_default();
        let refresh = row
            .refresh
            .as_deref()
            .and_then(|b| vault.decrypt(b).ok())
            .unwrap_or_default();
        if refresh.is_empty() && access.is_empty() {
            None
        } else {
            Some((access, refresh))
        }
    }

    pub async fn decrypt_account_tokens(&self, account_id: i32) -> Option<CachedTokenPair> {
        let _ = self.vault.as_ref()?;
        let acc_row = get_account(&self.pool, account_id).await.ok()??;
        self.decrypt_account_row(&acc_row)
    }

    pub async fn load_decrypted_tokens(&self) -> Option<(String, String)> {
        if let Ok(Some(primary)) = get_primary_account(&self.pool).await
            && let Some(pair) = self.decrypt_account_row(&primary)
        {
            return Some((pair.access, pair.refresh));
        }
        let _ = self.vault.as_ref()?;
        let row = get_tokens(&self.pool).await.ok()??;
        self.decrypt_legacy_token_row(&row)
    }

    pub async fn get_access_token_with_mode(
        &self,
        account_id: i32,
        mode: TokenRefreshMode<'_>,
    ) -> Result<String, ApiError> {
        let acct_lock = self.lock_for_account(account_id).await;
        let guard = acct_lock.lock_owned().await;

        // Always inspect in-memory cache first (even for `FailedToken`, so we detect when a sibling task
        // already rotated the token while we were waiting on `acct_lock`!).
        let cached = if mode == TokenRefreshMode::Force {
            None
        } else {
            self.token_cache.read().await.get(&account_id).cloned()
        };

        let mut is_legacy_account = false;
        let mut verified_in_db = false;
        let pair = match cached {
            Some(c) => c,
            None => {
                if let Some(replayed) = self.try_replay_emergency_journal_unlocked(account_id).await {
                    is_legacy_account = account_id <= 0;
                    replayed
                } else if account_id <= 0 {
                    is_legacy_account = true;
                    if let Some((a, r)) = self.load_decrypted_tokens().await {
                        CachedTokenPair {
                            region: token_region(&a, &r).to_owned(),
                            exp_unix: jwt_expiry_unix(&a),
                            access: a,
                            refresh: r,
                            auth_failed: false,
                        }
                    } else {
                        return Err(ApiError::Unauthorized);
                    }
                } else {
                    match get_account(&self.pool, account_id).await {
                        Ok(Some(acc)) => {
                            if !acc.enabled {
                                self.token_cache.write().await.remove(&account_id);
                                return Err(ApiError::Unauthorized);
                            }
                            verified_in_db = true;
                            match self.decrypt_account_row(&acc) {
                                Some(p) => p,
                                None => return Err(ApiError::Unauthorized),
                            }
                        }
                        Ok(None) => {
                            // Never silently fall back to legacy `private.tokens` for a deleted account ID!
                            warn!(account_id, "account no longer exists in tm_accounts; refusing legacy token fallback");
                            self.token_cache.write().await.remove(&account_id);
                            self.remove_emergency_journal(account_id);
                            return Err(ApiError::Unauthorized);
                        }
                        Err(e) => {
                            return Err(ApiError::Vault(format!(
                                "transient DB error reading account {account_id}: {e}"
                            )));
                        }
                    }
                }
            }
        };

        let now = Utc::now().timestamp();
        if !should_rotate_token(mode, &pair.access, pair.exp_unix, now) {
            self.token_cache
                .write()
                .await
                .insert(account_id, pair.clone());
            return Ok(pair.access);
        }

        if pair.refresh.is_empty() {
            return Err(ApiError::Unauthorized);
        }
        let vault = self
            .vault
            .as_ref()
            .ok_or_else(|| ApiError::Vault("ENCRYPTION_KEY missing".to_owned()))?;

        // Resolve target table cleanly BEFORE rotating single-use refresh_token if we came from cache
        if !is_legacy_account && !verified_in_db && account_id > 0 {
            match get_account(&self.pool, account_id).await {
                Ok(Some(acc)) => {
                    if !acc.enabled {
                        self.token_cache.write().await.remove(&account_id);
                        return Err(ApiError::Unauthorized);
                    }
                    is_legacy_account = false;
                }
                Ok(None) => {
                    self.token_cache.write().await.remove(&account_id);
                    self.remove_emergency_journal(account_id);
                    return Err(ApiError::Unauthorized);
                }
                Err(e) => {
                    return Err(ApiError::Vault(format!(
                        "aborting token rotation due to DB check error for account {account_id}: {e}"
                    )));
                }
            }
        }

        // Tesla refresh tokens are single-use: once the OAuth call is sent, the rotated pair must
        // reach the cache and PostgreSQL (or the emergency journal). Run that step on its own task,
        // holding the account lock, so cancelling the caller (aborted stream supervisor, dropped
        // HTTP handler) cannot strand a rotated token half-way.
        let ctx = RotationCtx {
            http: self.http.clone(),
            pool: self.pool.clone(),
            vault: vault.clone(),
            token_cache: std::sync::Arc::clone(&self.token_cache),
            failed_accounts: std::sync::Arc::clone(&self.failed_accounts),
            journal_path: self.emergency_journal_path(account_id),
            account_id,
            is_legacy_account,
            pair,
            now,
        };
        run_to_completion(guard, rotate_and_persist(ctx))
            .await
            .unwrap_or_else(|e| Err(ApiError::Vault(format!("token rotation task failed: {e}"))))
    }

    /// Backwards-compatible wrapper mapping `force_refresh` to `TokenRefreshMode`.
    pub async fn get_valid_access_token_for_account(
        &self,
        account_id: i32,
        force_refresh: bool,
    ) -> Result<String, ApiError> {
        let mode = if force_refresh {
            TokenRefreshMode::Force
        } else {
            TokenRefreshMode::Normal
        };
        self.get_access_token_with_mode(account_id, mode).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singleflight_skips_second_rotation_when_token_already_changed() {
        let now = 1_800_000_000;
        let fresh_exp = Some(now + 3600);

        // Task A fails with "tok_v1"; cache still holds "tok_v1" -> must rotate
        assert!(should_rotate_token(
            TokenRefreshMode::FailedToken("tok_v1"),
            "tok_v1",
            fresh_exp,
            now
        ));

        // Task B waited on mutex while Task A rotated "tok_v1" -> "tok_v2":
        // cache now holds "tok_v2" != "tok_v1" -> MUST NOT rotate again!
        assert!(!should_rotate_token(
            TokenRefreshMode::FailedToken("tok_v1"),
            "tok_v2",
            fresh_exp,
            now
        ));

        // Explicit manual Force refresh always rotates
        assert!(should_rotate_token(
            TokenRefreshMode::Force,
            "tok_v2",
            fresh_exp,
            now
        ));

        // Near-expiry token (<= 5 min remaining) rotates in Normal mode
        assert!(should_rotate_token(
            TokenRefreshMode::Normal,
            "tok_v2",
            Some(now + 60),
            now
        ));
        // Empty access token always rotates in Normal mode
        assert!(should_rotate_token(
            TokenRefreshMode::Normal,
            "",
            None,
            now
        ));
        // Fresh access token (> 5 min remaining) does NOT rotate in Normal mode
        assert!(!should_rotate_token(
            TokenRefreshMode::Normal,
            "tok_v2",
            Some(now + 3600),
            now
        ));
    }

    #[tokio::test]
    async fn rotation_survives_caller_cancellation_and_holds_lock_until_done() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let persisted = Arc::new(AtomicBool::new(false));
        let guard = Arc::clone(&lock).lock_owned().await;
        let flag = Arc::clone(&persisted);
        let caller = run_to_completion(guard, async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            flag.store(true, Ordering::SeqCst);
        });
        // Caller is dropped mid-rotation (aborted stream supervisor / closed HTTP request).
        assert!(tokio::time::timeout(Duration::from_millis(10), caller).await.is_err());
        assert!(!persisted.load(Ordering::SeqCst));
        // A sibling waiting on the account lock must only get it after persistence finished.
        let _sibling = tokio::time::timeout(Duration::from_secs(2), lock.lock())
            .await
            .expect("lock released after detached rotation");
        assert!(persisted.load(Ordering::SeqCst), "rotation must run to completion");
    }

    #[test]
    fn emergency_token_journal_encrypts_and_roundtrips() {
        let vault = Vault::new("test-encryption-key-0123456789abcdef");
        let entry = EmergencyTokenJournal {
            account_id: 7,
            is_legacy: false,
            region: "cn".to_owned(),
            access: "acc_secret_token".to_owned(),
            refresh: "ref_secret_token".to_owned(),
            saved_at_unix: 1_800_000_000,
        };
        let raw_json = serde_json::to_string(&entry).unwrap();
        let ct = vault.encrypt(&raw_json).unwrap();
        assert!(!String::from_utf8_lossy(&ct).contains("acc_secret_token"));
        let pt = vault.decrypt(&ct).unwrap();
        let decoded: EmergencyTokenJournal = serde_json::from_str(&pt).unwrap();
        assert_eq!(decoded.account_id, 7);
        assert_eq!(decoded.region, "cn");
        assert_eq!(decoded.access, "acc_secret_token");
        assert_eq!(decoded.refresh, "ref_secret_token");

        let dir = std::env::temp_dir().join(format!("tm_tok_journal_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let jpath = dir.join(".rotated_token_acct_7.enc");
        let written = write_encrypted_journal_file(&jpath, &ct).unwrap();
        assert_eq!(written, jpath);
        assert_eq!(fs::read(&jpath).unwrap(), ct);
        let leftover_tmps = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftover_tmps, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
