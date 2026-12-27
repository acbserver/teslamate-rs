use std::fs;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tm_crypto_api::Vault;

const CONFIG_FILENAME: &str = ".cloud_backup_config.enc";
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloudProvider {
    #[default]
    Gcs,
    Gdrive,
    S3,
    Webdav,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloudBackupConfig {
    #[serde(default)]
    pub provider: CloudProvider,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub encrypt: bool,
    #[serde(default = "default_prefix")]
    pub prefix: String,
    // GCS
    #[serde(default)]
    pub gcs_bucket: String,
    #[serde(default)]
    pub gcs_service_account_json: String,
    // Google Drive
    #[serde(default)]
    pub gdrive_client_id: String,
    #[serde(default)]
    pub gdrive_client_secret: String,
    #[serde(default)]
    pub gdrive_refresh_token: String,
    #[serde(default)]
    pub gdrive_folder_id: String,
    // S3-compatible
    #[serde(default)]
    pub s3_endpoint: String,
    #[serde(default = "default_region")]
    pub s3_region: String,
    #[serde(default)]
    pub s3_bucket: String,
    #[serde(default)]
    pub s3_access_key_id: String,
    #[serde(default)]
    pub s3_secret_access_key: String,
    #[serde(default = "default_true")]
    pub s3_force_path_style: bool,
    // WebDAV
    #[serde(default)]
    pub webdav_url: String,
    #[serde(default)]
    pub webdav_username: String,
    #[serde(default)]
    pub webdav_password: String,
}

fn default_true() -> bool {
    true
}
fn default_prefix() -> String {
    "teslamate-backups".to_owned()
}
fn default_region() -> String {
    "auto".to_owned()
}

impl Default for CloudBackupConfig {
    fn default() -> Self {
        Self {
            provider: CloudProvider::Gcs,
            enabled: false,
            encrypt: true,
            prefix: default_prefix(),
            gcs_bucket: String::new(),
            gcs_service_account_json: String::new(),
            gdrive_client_id: String::new(),
            gdrive_client_secret: String::new(),
            gdrive_refresh_token: String::new(),
            gdrive_folder_id: String::new(),
            s3_endpoint: String::new(),
            s3_region: default_region(),
            s3_bucket: String::new(),
            s3_access_key_id: String::new(),
            s3_secret_access_key: String::new(),
            s3_force_path_style: true,
            webdav_url: String::new(),
            webdav_username: String::new(),
            webdav_password: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MaskedCloudBackupConfig {
    pub provider: CloudProvider,
    pub enabled: bool,
    pub encrypt: bool,
    pub prefix: String,
    pub gcs_bucket: String,
    pub has_gcs_service_account_json: bool,
    pub gdrive_client_id: String,
    pub has_gdrive_client_secret: bool,
    pub has_gdrive_refresh_token: bool,
    pub gdrive_folder_id: String,
    pub s3_endpoint: String,
    pub s3_region: String,
    pub s3_bucket: String,
    pub s3_access_key_id: String,
    pub has_s3_secret_access_key: bool,
    pub s3_force_path_style: bool,
    pub webdav_url: String,
    pub webdav_username: String,
    pub has_webdav_password: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CloudBackupConfigPatch {
    pub provider: Option<CloudProvider>,
    pub enabled: Option<bool>,
    pub encrypt: Option<bool>,
    pub prefix: Option<String>,
    pub gcs_bucket: Option<String>,
    pub gcs_service_account_json: Option<String>,
    pub gdrive_client_id: Option<String>,
    pub gdrive_client_secret: Option<String>,
    pub gdrive_refresh_token: Option<String>,
    pub gdrive_folder_id: Option<String>,
    pub s3_endpoint: Option<String>,
    pub s3_region: Option<String>,
    pub s3_bucket: Option<String>,
    pub s3_access_key_id: Option<String>,
    pub s3_secret_access_key: Option<String>,
    pub s3_force_path_style: Option<bool>,
    pub webdav_url: Option<String>,
    pub webdav_username: Option<String>,
    pub webdav_password: Option<String>,
}

impl CloudBackupConfig {
    pub fn to_masked(&self) -> MaskedCloudBackupConfig {
        MaskedCloudBackupConfig {
            provider: self.provider.clone(),
            enabled: self.enabled,
            encrypt: self.encrypt,
            prefix: self.prefix.clone(),
            gcs_bucket: self.gcs_bucket.clone(),
            has_gcs_service_account_json: !self.gcs_service_account_json.trim().is_empty(),
            gdrive_client_id: self.gdrive_client_id.clone(),
            has_gdrive_client_secret: !self.gdrive_client_secret.trim().is_empty(),
            has_gdrive_refresh_token: !self.gdrive_refresh_token.trim().is_empty(),
            gdrive_folder_id: self.gdrive_folder_id.clone(),
            s3_endpoint: self.s3_endpoint.clone(),
            s3_region: self.s3_region.clone(),
            s3_bucket: self.s3_bucket.clone(),
            s3_access_key_id: self.s3_access_key_id.clone(),
            has_s3_secret_access_key: !self.s3_secret_access_key.trim().is_empty(),
            s3_force_path_style: self.s3_force_path_style,
            webdav_url: self.webdav_url.clone(),
            webdav_username: self.webdav_username.clone(),
            has_webdav_password: !self.webdav_password.trim().is_empty(),
        }
    }

    pub fn apply_patch(&mut self, patch: CloudBackupConfigPatch) {
        if let Some(v) = patch.provider {
            self.provider = v;
        }
        if let Some(v) = patch.enabled {
            self.enabled = v;
        }
        if let Some(v) = patch.encrypt {
            self.encrypt = v;
        }
        if let Some(v) = patch.prefix {
            self.prefix = v.trim_matches('/').to_owned();
        }
        if let Some(v) = patch.gcs_bucket {
            self.gcs_bucket = v.trim().to_owned();
        }
        if let Some(v) = patch.gcs_service_account_json.filter(|s| !s.trim().is_empty()) {
            self.gcs_service_account_json = v;
        }
        if let Some(v) = patch.gdrive_client_id {
            self.gdrive_client_id = v.trim().to_owned();
        }
        if let Some(v) = patch.gdrive_client_secret.filter(|s| !s.trim().is_empty()) {
            self.gdrive_client_secret = v.trim().to_owned();
        }
        if let Some(v) = patch.gdrive_refresh_token.filter(|s| !s.trim().is_empty()) {
            self.gdrive_refresh_token = v.trim().to_owned();
        }
        if let Some(v) = patch.gdrive_folder_id {
            self.gdrive_folder_id = v.trim().to_owned();
        }
        if let Some(v) = patch.s3_endpoint {
            self.s3_endpoint = v.trim().trim_end_matches('/').to_owned();
        }
        if let Some(v) = patch.s3_region {
            self.s3_region = v.trim().to_owned();
        }
        if let Some(v) = patch.s3_bucket {
            self.s3_bucket = v.trim().to_owned();
        }
        if let Some(v) = patch.s3_access_key_id {
            self.s3_access_key_id = v.trim().to_owned();
        }
        if let Some(v) = patch.s3_secret_access_key.filter(|s| !s.trim().is_empty()) {
            self.s3_secret_access_key = v.trim().to_owned();
        }
        if let Some(v) = patch.s3_force_path_style {
            self.s3_force_path_style = v;
        }
        if let Some(v) = patch.webdav_url {
            self.webdav_url = v.trim().trim_end_matches('/').to_owned();
        }
        if let Some(v) = patch.webdav_username {
            self.webdav_username = v;
        }
        if let Some(v) = patch.webdav_password.filter(|s| !s.trim().is_empty()) {
            self.webdav_password = v;
        }
    }
}

fn default_manifest_version() -> u32 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloudSnapshotManifest {
    pub id: String,
    pub created_at: String,
    pub schema_version: Option<i64>,
    pub encrypted: bool,
    pub total_raw_bytes: u64,
    pub uploaded_bytes: u64,
    pub total_chunks: usize,
    pub uploaded_chunks: usize,
    pub reused_chunks: usize,
    pub dedup_pct: f64,
    pub chunks: Vec<String>,
    #[serde(default = "default_manifest_version")]
    pub manifest_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunk_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_sha256: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CloudBackupProgress {
    pub running: bool,
    pub phase: String,
    pub chunks_total: usize,
    pub chunks_uploaded: usize,
    pub chunks_reused: usize,
    pub bytes_uploaded: u64,
    pub total_raw_bytes: u64,
    pub dedup_pct: f64,
    pub message: Option<String>,
}

pub fn load_config(dir: &Path, vault: Option<&Vault>) -> Result<CloudBackupConfig, String> {
    let path = dir.join(CONFIG_FILENAME);
    if !path.is_file() {
        return Ok(CloudBackupConfig::default());
    }
    let raw = fs::read(&path).map_err(|e| format!("failed to read cloud config: {e}"))?;
    let v = vault.ok_or_else(|| {
        "ENCRYPTION_KEY is required to read encrypted cloud backup configuration".to_owned()
    })?;
    let json_str = v
        .decrypt(&raw)
        .map_err(|e| format!("failed to decrypt cloud config: {e}"))?;
    serde_json::from_str(&json_str).map_err(|e| format!("invalid cloud config json: {e}"))
}

pub fn save_config(dir: &Path, vault: Option<&Vault>, cfg: &CloudBackupConfig) -> Result<(), String> {
    let v = vault.ok_or_else(|| {
        "ENCRYPTION_KEY must be set before saving cloud backup credentials".to_owned()
    })?;
    fs::create_dir_all(dir).map_err(|e| format!("failed to create config dir: {e}"))?;
    let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    let bytes = v
        .encrypt(&json)
        .map_err(|e| format!("failed to encrypt cloud config: {e}"))?;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("{CONFIG_FILENAME}.{}.{seq}.tmp", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("failed to open cloud config temp file: {e}"))?;
        if let Err(e) = f.write_all(&bytes).and_then(|()| f.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("failed to write cloud config: {e}"));
        }
    }
    #[cfg(not(unix))]
    if let Err(e) = fs::write(&tmp, &bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to write cloud config: {e}"));
    }
    if let Err(e) = fs::rename(&tmp, dir.join(CONFIG_FILENAME)) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to persist cloud config: {e}"));
    }
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

pub(super) fn snapshot_rel_path(prefix: &str, id: &str) -> String {
    if prefix.is_empty() {
        format!("snapshots/{id}.json")
    } else {
        format!("{prefix}/snapshots/{id}.json")
    }
}

pub(super) fn snapshots_prefix(prefix: &str) -> String {
    if prefix.is_empty() {
        "snapshots/".to_owned()
    } else {
        format!("{prefix}/snapshots/")
    }
}

pub(super) fn chunks_prefix(prefix: &str) -> String {
    if prefix.is_empty() {
        "chunks/".to_owned()
    } else {
        format!("{prefix}/chunks/")
    }
}

pub fn validate_snapshot_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 80
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("invalid snapshot id".to_owned());
    }
    Ok(())
}
