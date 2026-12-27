use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
use chrono::Utc;
use futures_util::stream::StreamExt;
use hmac::{Hmac, Mac};
use reqwest::Client;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use super::chunking::{
    check_snapshot_key, chunk_rel_path_for_ref, decode_chunk_strict, hex_encode,
    is_valid_chunk_ref, manifest_chunk_ref, sha256_hex, validate_manifest,
};
use super::config::{
    CloudBackupConfig, CloudProvider, CloudSnapshotManifest, chunks_prefix,
    snapshot_rel_path, snapshots_prefix, validate_snapshot_id,
};

#[derive(Deserialize)]
struct GcsServiceAccount {
    client_email: String,
    private_key: String,
    #[serde(default = "default_token_uri")]
    token_uri: String,
}

fn default_token_uri() -> String {
    "https://oauth2.googleapis.com/token".to_owned()
}

fn pem_to_der(pem: &str) -> Result<Vec<u8>, String> {
    let b64: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    B64_STD
        .decode(b64.as_bytes())
        .map_err(|e| format!("invalid PEM private_key base64: {e}"))
}

async fn exchange_gcs_token(http: &Client, sa_json: &str) -> Result<String, String> {
    let sa: GcsServiceAccount = serde_json::from_str(sa_json)
        .map_err(|e| format!("invalid GCS service account JSON: {e}"))?;
    if sa.token_uri != "https://oauth2.googleapis.com/token" {
        return Err("GCS service account token_uri must be https://oauth2.googleapis.com/token".to_owned());
    }
    let priv_pem = sa.private_key;

    let now = Utc::now().timestamp();
    let header = B64_URL.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = serde_json::json!({
        "iss": sa.client_email,
        "scope": "https://www.googleapis.com/auth/devstorage.read_write",
        "aud": sa.token_uri,
        "iat": now,
        "exp": now + 3500,
    });
    let claims_b64 = B64_URL.encode(claims.to_string().as_bytes());
    let signing_input = format!("{header}.{claims_b64}");

    let jwt = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let der = pem_to_der(&priv_pem)?;
        let key_pair = RsaKeyPair::from_pkcs8(&der)
            .map_err(|e| format!("failed to load PKCS8 RSA private key: {e}"))?;
        let rng = ring::rand::SystemRandom::new();
        let mut sig = vec![0u8; key_pair.public().modulus_len()];
        key_pair
            .sign(&RSA_PKCS1_SHA256, &rng, signing_input.as_bytes(), &mut sig)
            .map_err(|_| "JWT RS256 signing failed".to_owned())?;
        Ok(format!("{signing_input}.{}", B64_URL.encode(&sig)))
    })
    .await
    .map_err(|e| format!("JWT signing worker failed: {e}"))??;

    let resp = http
        .post(&sa.token_uri)
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", jwt.as_str()),
        ])
        .send()
        .await
        .map_err(|e| format!("GCS OAuth request failed: {e}"))?;
    let status = resp.status();
    let raw = read_response_bytes_capped(resp, 64 * 1024, "GCS OAuth").await?;
    let body_text = String::from_utf8_lossy(&raw);
    if !status.is_success() {
        return Err(format!("GCS OAuth error {status}: {}", trunc_err_body(&body_text)));
    }
    let body: serde_json::Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("GCS OAuth response parse failed: {e}"))?;
    body.get("access_token")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .ok_or_else(|| "GCS OAuth response missing access_token".to_owned())
}

async fn exchange_gdrive_token(http: &Client, cfg: &CloudBackupConfig) -> Result<String, String> {
    if cfg.gdrive_client_id.is_empty()
        || cfg.gdrive_client_secret.is_empty()
        || cfg.gdrive_refresh_token.is_empty()
    {
        return Err("Google Drive OAuth client_id, client_secret, and refresh_token are required".to_owned());
    }
    let resp = http
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", cfg.gdrive_client_id.as_str()),
            ("client_secret", cfg.gdrive_client_secret.as_str()),
            ("refresh_token", cfg.gdrive_refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .await
        .map_err(|e| format!("Google Drive token request failed: {e}"))?;
    let status = resp.status();
    let raw = read_response_bytes_capped(resp, 64 * 1024, "Google Drive OAuth").await?;
    let body_text = String::from_utf8_lossy(&raw);
    if !status.is_success() {
        return Err(format!(
            "Google Drive OAuth error {status}: {}",
            trunc_err_body(&body_text)
        ));
    }
    let body: serde_json::Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("Google Drive token parse failed: {e}"))?;
    body.get("access_token")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .ok_or_else(|| "Google Drive token missing access_token".to_owned())
}

type HmacSha256 = Hmac<Sha256>;

fn hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC key");
    mac.update(msg);
    mac.finalize().into_bytes().to_vec()
}

/// Pure-Rust AWS Signature V4 signer (usable against AWS S3, R2, B2, OSS, COS, MinIO).
#[allow(clippy::too_many_arguments)]
pub fn sign_s3_v4_headers(
    method: &str,
    host: &str,
    canonical_uri: &str,
    canonical_query: &str,
    payload: &[u8],
    region: &str,
    access_key: &str,
    secret_key: &str,
    now: chrono::DateTime<Utc>,
) -> Vec<(&'static str, String)> {
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let payload_hash = sha256_hex(payload);

    let canonical_headers = format!(
        "host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n"
    );
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical_req = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let cred_scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{cred_scope}\n{}",
        sha256_hex(canonical_req.as_bytes())
    );

    let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let sig = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{cred_scope}, SignedHeaders={signed_headers}, Signature={sig}"
    );
    vec![
        ("x-amz-date", amz_date),
        ("x-amz-content-sha256", payload_hash),
        ("Authorization", auth),
    ]
}

fn s3_url_parts(cfg: &CloudBackupConfig, key: &str, query: &str) -> Result<(String, String, String), String> {
    let base = if cfg.s3_endpoint.is_empty() {
        format!("https://s3.{}.amazonaws.com", cfg.s3_region)
    } else {
        cfg.s3_endpoint.clone()
    };
    let parsed = url::Url::parse(&base).map_err(|e| format!("invalid S3 endpoint URL: {e}"))?;
    let scheme = parsed.scheme();
    let base_host = parsed
        .host_str()
        .ok_or_else(|| "S3 endpoint missing host".to_owned())?;
    let port_suffix = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let base_path = parsed.path().trim_end_matches('/');

    let clean_key = key.trim_start_matches('/');
    let (host, path) = if cfg.s3_force_path_style || cfg.s3_bucket.is_empty() {
        let p = if clean_key.is_empty() {
            format!("{base_path}/{}/", cfg.s3_bucket)
        } else {
            format!("{base_path}/{}/{}", cfg.s3_bucket, clean_key)
        };
        (format!("{base_host}{port_suffix}"), p)
    } else {
        let p = if clean_key.is_empty() {
            format!("{base_path}/")
        } else {
            format!("{base_path}/{clean_key}")
        };
        (format!("{}.{base_host}{port_suffix}", cfg.s3_bucket), p)
    };
    let full_url = if query.is_empty() {
        format!("{scheme}://{host}{path}")
    } else {
        format!("{scheme}://{host}{path}?{query}")
    };
    Ok((host, path, full_url))
}

const MAX_CLOUD_CHUNK_BYTES: usize = 8 * 1024 * 1024;
const MAX_CLOUD_LIST_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLOUD_LIST_PAGES: usize = 256;

async fn read_response_bytes_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
    ctx: &str,
) -> Result<Vec<u8>, String> {
    if let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        return Err(format!("{ctx} response exceeds {max_bytes}-byte safety cap"));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("{ctx} read failed: {e}"))? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("{ctx} response exceeds {max_bytes}-byte safety cap"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn trunc_err_body(s: &str) -> &str {
    const MAX: usize = 512;
    if s.len() <= MAX {
        return s.trim();
    }
    let mut end = MAX;
    while !s.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    s[..end].trim()
}

fn validate_cloud_token(val: &str, label: &str, allow_empty: bool) -> Result<(), String> {
    if val.is_empty() {
        return if allow_empty {
            Ok(())
        } else {
            Err(format!("{label} is required"))
        };
    }
    if val.contains("..")
        || val
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b'@' | b'?' | b'#'))
    {
        return Err(format!("{label} contains disallowed characters"));
    }
    Ok(())
}

fn is_forbidden_metadata_ip(ip: std::net::IpAddr) -> bool {
    let is_meta_v4 = |v4: std::net::Ipv4Addr| {
        (v4.octets()[0] == 169 && v4.octets()[1] == 254)
            || v4 == std::net::Ipv4Addr::new(100, 100, 100, 200)
    };
    match ip {
        std::net::IpAddr::V4(v4) => is_meta_v4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_meta_v4(v4);
            }
            let segs = v6.segments();
            (segs[0] & 0xffc0) == 0xfe80
                || v6 == "fd00:ec2::254".parse::<std::net::Ipv6Addr>().expect("valid v6")
        }
    }
}

fn validate_safe_remote_url(raw: &str, label: &str) -> Result<(), String> {
    let parsed = url::Url::parse(raw).map_err(|e| format!("invalid {label} URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("{label} must use http:// or https://"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("{label} missing host"))?;
    let host_lc = host.to_ascii_lowercase();
    if host_lc == "metadata.google.internal" || host_lc.ends_with(".metadata.google.internal") {
        return Err(format!("{label} host is disallowed"));
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<std::net::IpAddr>()
        && is_forbidden_metadata_ip(ip)
    {
        return Err(format!("{label} IP address is disallowed"));
    }
    Ok(())
}

fn build_no_redirect_client(fallback: &Client) -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(35))
        .build()
        .unwrap_or_else(|_| fallback.clone())
}

async fn build_pinned_remote_client(raw_url: &str, label: &str) -> Result<Client, String> {
    validate_safe_remote_url(raw_url, label)?;
    let parsed = url::Url::parse(raw_url).map_err(|e| format!("invalid {label} URL: {e}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("{label} missing host"))?;
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    let port = parsed.port_or_known_default().unwrap_or(443);

    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(35));

    if clean_host.parse::<std::net::IpAddr>().is_err() {
        let resolved = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::net::lookup_host((clean_host, port)),
        )
        .await
        .map_err(|_| format!("{label} DNS lookup timed out"))?
        .map_err(|e| format!("{label} DNS lookup failed: {e}"))?;

        let mut addrs = Vec::new();
        for sa in resolved {
            if is_forbidden_metadata_ip(sa.ip()) {
                return Err(format!("{label} resolved to disallowed metadata IP"));
            }
            addrs.push(sa);
        }
        if addrs.is_empty() {
            return Err(format!("{label} DNS lookup returned no addresses"));
        }
        builder = builder.resolve_to_addrs(clean_host, &addrs);
    }

    builder
        .build()
        .map_err(|e| format!("failed to build {label} HTTP client: {e}"))
}

trait CheckedJsonExt {
    async fn into_checked_json(self, label: &str) -> Result<serde_json::Value, String>;
}

impl CheckedJsonExt for reqwest::Response {
    async fn into_checked_json(self, label: &str) -> Result<serde_json::Value, String> {
        let status = self.status();
        let raw = read_response_bytes_capped(self, MAX_CLOUD_LIST_BYTES, label).await?;
        let text = String::from_utf8_lossy(&raw);
        if !status.is_success() {
            return Err(format!("{label} error {status}: {}", trunc_err_body(&text)));
        }
        serde_json::from_slice(&raw).map_err(|e| format!("{label} parse failed: {e}"))
    }
}

fn unescape_xml_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#x2F;", "/")
        .replace("&#x2f;", "/")
        .replace("&#47;", "/")
        .replace("&amp;", "&")
}

fn extract_xml_tags(xml: &str, tag: &str) -> Vec<String> {
    let tag_lc = tag.to_ascii_lowercase();
    let bytes = xml.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(rel_lt) = xml[i..].find('<') {
        let lt = i + rel_lt;
        let Some(rel_gt) = xml[lt..].find('>') else {
            break;
        };
        let gt = lt + rel_gt;
        let raw_tag = &bytes[lt + 1..gt];
        // Match opening tag without attributes/self-close: <tag> or <ns:tag>
        if !raw_tag.is_empty() && raw_tag[0] != b'/' && raw_tag[0] != b'?' && raw_tag[0] != b'!' && !raw_tag.ends_with(b"/") {
            let tag_head = &xml[lt + 1..gt];
            let name_only = tag_head.split_whitespace().next().unwrap_or("");
            let local = name_only.rsplit_once(':').map(|(_, l)| l).unwrap_or(name_only);
            if local.eq_ignore_ascii_case(&tag_lc) {
                let close_suffix = format!("</{name_only}>");
                let bare_close = format!("</{tag}>");
                let close_bytes = close_suffix.as_bytes();
                let bare_bytes = bare_close.as_bytes();
                let content_start = gt + 1;
                // Case-insensitive search for matching closing tag (or unqualified </tag>)
                let rest = &xml[content_start..];
                let rest_bytes = rest.as_bytes();
                let found_end = rest
                    .char_indices()
                    .find_map(|(pos, ch)| {
                        if ch != '<' {
                            return None;
                        }
                        if rest_bytes
                            .get(pos..pos + close_bytes.len())
                            .is_some_and(|s| s.eq_ignore_ascii_case(close_bytes))
                        {
                            Some((pos, close_bytes.len()))
                        } else if rest_bytes
                            .get(pos..pos + bare_bytes.len())
                            .is_some_and(|s| s.eq_ignore_ascii_case(bare_bytes))
                        {
                            Some((pos, bare_bytes.len()))
                        } else {
                            None
                        }
                    });
                if let Some((end_rel, close_len)) = found_end {
                    out.push(unescape_xml_entities(rest[..end_rel].trim()));
                    i = content_start + end_rel + close_len;
                    continue;
                }
            }
        }
        i = gt + 1;
    }
    out
}

fn percent_encode_component(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub(super) fn encode_webdav_rel_path(rel_path: &str) -> String {
    rel_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_encode_component)
        .collect::<Vec<_>>()
        .join("/")
}

pub struct RemoteStorage {
    http: Client,
    pub(super) cfg: CloudBackupConfig,
    gcs_token: Option<String>,
    gdrive_token: Option<String>,
    gdrive_chunks_folder: Option<String>,
    gdrive_snaps_folder: Option<String>,
    webdav_known_dirs: RwLock<HashSet<String>>,
}

impl RemoteStorage {
    pub async fn connect(http: Client, mut cfg: CloudBackupConfig) -> Result<Self, String> {
        cfg.prefix = cfg.prefix.trim_matches('/').to_owned();
        validate_cloud_token(&cfg.prefix, "backup prefix", true)?;
        let no_redir = build_no_redirect_client(&http);
        let mut st = Self {
            http: no_redir,
            cfg,
            gcs_token: None,
            gdrive_token: None,
            gdrive_chunks_folder: None,
            gdrive_snaps_folder: None,
            webdav_known_dirs: RwLock::new(HashSet::new()),
        };
        match st.cfg.provider {
            CloudProvider::Gcs => {
                if st.cfg.gcs_bucket.is_empty() || st.cfg.gcs_service_account_json.is_empty() {
                    return Err("GCS bucket and service account JSON are required".to_owned());
                }
                st.gcs_token = Some(exchange_gcs_token(&st.http, &st.cfg.gcs_service_account_json).await?);
            }
            CloudProvider::Gdrive => {
                let tok = exchange_gdrive_token(&st.http, &st.cfg).await?;
                st.gdrive_token = Some(tok);
                st.ensure_gdrive_folders().await?;
            }
            CloudProvider::S3 => {
                validate_cloud_token(&st.cfg.s3_region, "S3 region", false)?;
                validate_cloud_token(&st.cfg.s3_bucket, "S3 bucket", false)?;
                if st.cfg.s3_bucket.is_empty()
                    || st.cfg.s3_access_key_id.is_empty()
                    || st.cfg.s3_secret_access_key.is_empty()
                {
                    return Err("S3 bucket, access_key_id, and secret_access_key are required".to_owned());
                }
                if !st.cfg.s3_endpoint.is_empty() {
                    validate_safe_remote_url(&st.cfg.s3_endpoint, "S3 endpoint")?;
                    let (_, _, probe_url) = s3_url_parts(&st.cfg, "", "")?;
                    st.http = build_pinned_remote_client(&probe_url, "S3 endpoint").await?;
                }
            }
            CloudProvider::Webdav => {
                if st.cfg.webdav_url.is_empty() {
                    return Err("WebDAV URL is required".to_owned());
                }
                st.http = build_pinned_remote_client(&st.cfg.webdav_url, "WebDAV URL").await?;
            }
        }
        Ok(st)
    }

    async fn gdrive_find_or_create_folder(&self, parent_id: &str, name: &str) -> Result<String, String> {
        let tok = self.gdrive_token.as_deref().ok_or("no gdrive token")?;
        let q = format!(
            "'{parent_id}' in parents and name = '{}' and mimeType = 'application/vnd.google-apps.folder' and trashed = false",
            name.replace('\\', "\\\\").replace('\'', "\\'")
        );
        let url = format!(
            "{}://www.googleapis.com/drive/v3/files?q={}&fields=files(id,name)&pageSize=1",
            "https",
            percent_encode_component(&q)
        );
        let r: serde_json::Value = self
            .http
            .get(&url)
            .bearer_auth(tok)
            .send()
            .await
            .map_err(|e| format!("Drive folder lookup failed: {e}"))?
            .into_checked_json("Drive folder lookup")
            .await?;
        if let Some(id) = r
            .get("files")
            .and_then(|f| f.as_array())
            .and_then(|a| a.first())
            .and_then(|x| x.get("id"))
            .and_then(|s| s.as_str())
        {
            return Ok(id.to_owned());
        }
        let body = serde_json::json!({
            "name": name,
            "mimeType": "application/vnd.google-apps.folder",
            "parents": [parent_id],
        });
        let created: serde_json::Value = self
            .http
            .post("https://www.googleapis.com/drive/v3/files?fields=id")
            .bearer_auth(tok)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Drive create folder failed: {e}"))?
            .into_checked_json("Drive create folder")
            .await?;
        created
            .get("id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .ok_or_else(|| format!("Drive folder create missing id: {created}"))
    }

    async fn ensure_gdrive_folders(&mut self) -> Result<(), String> {
        let root_parent = if self.cfg.gdrive_folder_id.is_empty() {
            "root".to_owned()
        } else {
            self.cfg.gdrive_folder_id.clone()
        };
        let base_folder = if self.cfg.prefix.is_empty() {
            root_parent
        } else {
            self.gdrive_find_or_create_folder(&root_parent, &self.cfg.prefix).await?
        };
        self.gdrive_chunks_folder =
            Some(self.gdrive_find_or_create_folder(&base_folder, "chunks").await?);
        self.gdrive_snaps_folder =
            Some(self.gdrive_find_or_create_folder(&base_folder, "snapshots").await?);
        Ok(())
    }

    async fn gdrive_list_folder_files(&self, folder_id: &str) -> Result<HashMap<String, String>, String> {
        let tok = self.gdrive_token.as_deref().ok_or("no gdrive token")?;
        let mut out = HashMap::new();
        let mut page_token: Option<String> = None;
        let mut seen_tokens = std::collections::HashSet::new();
        let q = format!("'{folder_id}' in parents and trashed = false");
        for page in 0..MAX_CLOUD_LIST_PAGES {
            let mut url = format!(
                "https://www.googleapis.com/drive/v3/files?q={}&fields=nextPageToken,files(id,name)&pageSize=1000",
                percent_encode_component(&q)
            );
            if let Some(pt) = page_token.as_deref() {
                url.push_str("&pageToken=");
                url.push_str(&percent_encode_component(pt));
            }
            let r: serde_json::Value = self
                .http
                .get(&url)
                .bearer_auth(tok)
                .send()
                .await
                .map_err(|e| format!("Drive list failed: {e}"))?
                .into_checked_json("Drive list")
                .await?;
            if let Some(arr) = r.get("files").and_then(|v| v.as_array()) {
                for item in arr {
                    if let (Some(id), Some(name)) = (
                        item.get("id").and_then(|s| s.as_str()),
                        item.get("name").and_then(|s| s.as_str()),
                    ) {
                        out.insert(name.to_owned(), id.to_owned());
                    }
                }
            }
            match r.get("nextPageToken").and_then(|v| v.as_str()) {
                Some(nt) if !nt.is_empty() => {
                    if !seen_tokens.insert(nt.to_owned()) || page + 1 == MAX_CLOUD_LIST_PAGES {
                        return Err("Drive list pagination exceeded safety limit or repeated page token".to_owned());
                    }
                    page_token = Some(nt.to_owned());
                }
                _ => break,
            }
        }
        Ok(out)
    }

    async fn gdrive_upload_file(&self, folder_id: &str, name: &str, bytes: &[u8]) -> Result<(), String> {
        let tok = self.gdrive_token.as_deref().ok_or("no gdrive token")?;
        let boundary = "tm_multipart_9d3a1f7";
        let meta = serde_json::json!({
            "name": name,
            "parents": [folder_id],
        })
        .to_string();
        let mut body = Vec::with_capacity(meta.len() + bytes.len() + 256);
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let resp = self
            .http
            .post("https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart")
            .bearer_auth(tok)
            .header(
                "Content-Type",
                format!("multipart/related; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .map_err(|e| format!("Drive upload failed: {e}"))?;
        if !resp.status().is_success() {
            let st = resp.status();
            let raw = read_response_bytes_capped(resp, 64 * 1024, "Drive upload error")
                .await
                .unwrap_or_default();
            let t = String::from_utf8_lossy(&raw);
            return Err(format!("Drive upload error {st}: {}", trunc_err_body(&t)));
        }
        Ok(())
    }

    pub async fn test_connection(&self) -> Result<String, String> {
        let snaps = self.list_snapshots().await?;
        Ok(format!(
            "Connected to {:?} backend cleanly ({} snapshots found)",
            self.cfg.provider,
            snaps.len()
        ))
    }

    pub async fn list_existing_chunks(&self) -> Result<HashSet<String>, String> {
        let mut out = HashSet::new();
        let pfx = chunks_prefix(&self.cfg.prefix);
        match self.cfg.provider {
            CloudProvider::Gcs => {
                let tok = self.gcs_token.as_deref().ok_or("no gcs token")?;
                let mut page_token: Option<String> = None;
                let mut seen_tokens: HashSet<String> = HashSet::new();
                for page in 0..MAX_CLOUD_LIST_PAGES {
                    let mut url = format!(
                        "https://storage.googleapis.com/storage/v1/b/{}/o?prefix={}&fields=nextPageToken,items(name)",
                        percent_encode_component(&self.cfg.gcs_bucket),
                        percent_encode_component(&pfx),
                    );
                    if let Some(pt) = page_token.as_deref() {
                        url.push_str("&pageToken=");
                        url.push_str(&percent_encode_component(pt));
                    }
                    let resp = self
                        .http
                        .get(&url)
                        .bearer_auth(tok)
                        .send()
                        .await
                        .map_err(|e| format!("GCS list failed: {e}"))?;
                    if !resp.status().is_success() {
                        let st = resp.status();
                        let t = String::from_utf8_lossy(
                            &read_response_bytes_capped(resp, 64 * 1024, "GCS list error")
                                .await
                                .unwrap_or_default(),
                        )
                        .into_owned();
                        return Err(format!("GCS list error {st}: {}", trunc_err_body(&t)));
                    }
                    let raw = read_response_bytes_capped(resp, MAX_CLOUD_LIST_BYTES, "GCS list").await?;
                    let v: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                    if let Some(items) = v.get("items").and_then(|x| x.as_array()) {
                        for it in items {
                            if let Some(name) = it.get("name").and_then(|s| s.as_str())
                                && let Some(stem) = name.rsplit('/').next().and_then(|f| f.strip_suffix(".bin"))
                                && is_valid_chunk_ref(stem)
                            {
                                out.insert(stem.to_owned());
                            }
                        }
                    }
                    match v.get("nextPageToken").and_then(|s| s.as_str()) {
                        Some(nt) if !nt.is_empty() => {
                            if !seen_tokens.insert(nt.to_owned()) || page + 1 == MAX_CLOUD_LIST_PAGES {
                                return Err("GCS list pagination cycle or limit exceeded".to_owned());
                            }
                            page_token = Some(nt.to_owned());
                        }
                        _ => break,
                    }
                }
            }
            CloudProvider::Gdrive => {
                let fid = self.gdrive_chunks_folder.as_deref().ok_or("missing chunks folder")?;
                let files = self.gdrive_list_folder_files(fid).await?;
                for name in files.keys() {
                    if let Some(stem) = name.strip_suffix(".bin")
                        && is_valid_chunk_ref(stem)
                    {
                        out.insert(stem.to_owned());
                    }
                }
            }
            CloudProvider::S3 => {
                let mut cont: Option<String> = None;
                let mut seen_tokens: HashSet<String> = HashSet::new();
                for page in 0..MAX_CLOUD_LIST_PAGES {
                    let query = if let Some(ct) = cont.as_deref() {
                        format!(
                            "continuation-token={}&list-type=2&prefix={}",
                            percent_encode_component(ct),
                            percent_encode_component(&pfx),
                        )
                    } else {
                        format!("list-type=2&prefix={}", percent_encode_component(&pfx))
                    };
                    let (host, path, full_url) = s3_url_parts(&self.cfg, "", &query)?;
                    let hdrs = sign_s3_v4_headers(
                        "GET",
                        &host,
                        &path,
                        &query,
                        b"",
                        &self.cfg.s3_region,
                        &self.cfg.s3_access_key_id,
                        &self.cfg.s3_secret_access_key,
                        Utc::now(),
                    );
                    let mut req = self.http.get(&full_url);
                    for (k, v) in hdrs {
                        req = req.header(k, v);
                    }
                    let resp = req.send().await.map_err(|e| format!("S3 list failed: {e}"))?;
                    let st = resp.status();
                    let raw = read_response_bytes_capped(resp, MAX_CLOUD_LIST_BYTES, "S3 list").await?;
                    let xml = String::from_utf8_lossy(&raw);
                    if !st.is_success() {
                        return Err(format!("S3 list error {st}: {}", trunc_err_body(&xml)));
                    }
                    for key in extract_xml_tags(&xml, "Key") {
                        if let Some(stem) = key.rsplit('/').next().and_then(|f| f.strip_suffix(".bin"))
                            && is_valid_chunk_ref(stem)
                        {
                            out.insert(stem.to_owned());
                        }
                    }
                    let truncated = extract_xml_tags(&xml, "IsTruncated")
                        .first()
                        .is_some_and(|s| s == "true");
                    if truncated {
                        cont = extract_xml_tags(&xml, "NextContinuationToken").into_iter().next();
                        match cont.as_deref() {
                            Some(ct) if !ct.is_empty() => {
                                if !seen_tokens.insert(ct.to_owned()) || page + 1 == MAX_CLOUD_LIST_PAGES {
                                    return Err("S3 list pagination cycle or limit exceeded".to_owned());
                                }
                            }
                            _ => break,
                        }
                    } else {
                        break;
                    }
                }
            }
            CloudProvider::Webdav => {
                let base_chunks = self
                    .ensure_webdav_dir(&chunks_prefix(&self.cfg.prefix))
                    .await;
                let propfind = |url: String, depth: &'static str| {
                    self.http
                        .request(reqwest::Method::from_bytes(b"PROPFIND").unwrap(), url)
                        .basic_auth(&self.cfg.webdav_username, Some(&self.cfg.webdav_password))
                        .header("Depth", depth)
                        .send()
                };
                let resp = propfind(format!("{base_chunks}/"), "infinity")
                    .await
                    .map_err(|e| format!("WebDAV PROPFIND failed: {e}"))?;
                let st = resp.status();
                if st.is_success() || st.as_u16() == 207 {
                    let raw = read_response_bytes_capped(resp, MAX_CLOUD_LIST_BYTES, "WebDAV PROPFIND").await?;
                    let body = String::from_utf8_lossy(&raw);
                    for href in extract_xml_tags(&body, "href") {
                        if let Some(stem) = href.rsplit('/').next().and_then(|f| f.strip_suffix(".bin"))
                            && is_valid_chunk_ref(stem)
                        {
                            out.insert(stem.to_owned());
                        }
                    }
                } else if matches!(st.as_u16(), 400 | 403 | 501) {
                    // Nextcloud / nginx / Apache often disable `Depth: infinity`; fall back to
                    // `Depth: 1` on `chunks/` plus discovered 2-char hex fan-out subdirectories.
                    let _ = read_response_bytes_capped(resp, 64 * 1024, "WebDAV PROPFIND fallback").await;
                    let r1 = propfind(format!("{base_chunks}/"), "1")
                        .await
                        .map_err(|e| format!("WebDAV PROPFIND Depth:1 failed: {e}"))?;
                    let st1 = r1.status();
                    let raw1 = read_response_bytes_capped(r1, MAX_CLOUD_LIST_BYTES, "WebDAV PROPFIND Depth:1").await?;
                    let body1 = String::from_utf8_lossy(&raw1);
                    if !st1.is_success() && st1.as_u16() != 207 {
                        return Err(format!("WebDAV PROPFIND error {st1}: {}", trunc_err_body(&body1)));
                    }
                    let mut subdirs = Vec::new();
                    let mut seen_sub = HashSet::new();
                    for href in extract_xml_tags(&body1, "href") {
                        let clean = href.trim_end_matches('/');
                        if let Some(seg) = clean.rsplit('/').next() {
                            if let Some(stem) = seg.strip_suffix(".bin") {
                                if is_valid_chunk_ref(stem) {
                                    out.insert(stem.to_owned());
                                }
                            } else if seg.len() == 2
                                && seg.bytes().all(|b| b.is_ascii_hexdigit())
                                && seen_sub.insert(seg.to_ascii_lowercase())
                            {
                                subdirs.push(seg.to_owned());
                            }
                        }
                    }
                    let sub_lists: Vec<Result<Vec<String>, String>> =
                        futures_util::stream::iter(subdirs)
                            .map(|sub| {
                                let url = format!("{base_chunks}/{sub}/");
                                async move {
                                    let rs = propfind(url, "1")
                                        .await
                                        .map_err(|e| format!("WebDAV subdir PROPFIND failed: {e}"))?;
                                    let sts = rs.status();
                                    let raws = read_response_bytes_capped(rs, MAX_CLOUD_LIST_BYTES, "WebDAV subdir PROPFIND").await?;
                                    let bodys = String::from_utf8_lossy(&raws);
                                    if !sts.is_success() && sts.as_u16() != 207 {
                                        return Err(format!("WebDAV subdir PROPFIND error {sts}: {}", trunc_err_body(&bodys)));
                                    }
                                    let mut found = Vec::new();
                                    for href in extract_xml_tags(&bodys, "href") {
                                        if let Some(stem) = href.rsplit('/').next().and_then(|f| f.strip_suffix(".bin"))
                                            && is_valid_chunk_ref(stem)
                                        {
                                            found.push(stem.to_owned());
                                        }
                                    }
                                    Ok(found)
                                }
                            })
                            .buffer_unordered(8)
                            .collect()
                            .await;
                    for res in sub_lists {
                        for stem in res? {
                            out.insert(stem);
                        }
                    }
                } else {
                    let raw = read_response_bytes_capped(resp, 64 * 1024, "WebDAV PROPFIND error")
                        .await
                        .unwrap_or_default();
                    let body = String::from_utf8_lossy(&raw);
                    return Err(format!("WebDAV PROPFIND error {st}: {}", trunc_err_body(&body)));
                }
            }
        }
        Ok(out)
    }

    async fn ensure_webdav_dir(&self, rel_dir: &str) -> String {
        let enc_segs: Vec<String> = rel_dir
            .split('/')
            .filter(|s| !s.is_empty())
            .map(percent_encode_component)
            .collect();
        for i in 0..enc_segs.len() {
            let dir_url = format!("{}/{}", self.cfg.webdav_url, enc_segs[..=i].join("/"));
            let _ = self.webdav_mkcol(&dir_url).await;
        }
        if enc_segs.is_empty() {
            self.cfg.webdav_url.clone()
        } else {
            format!("{}/{}", self.cfg.webdav_url, enc_segs.join("/"))
        }
    }

    async fn webdav_mkcol(&self, url: &str) -> Result<(), String> {
        if self.webdav_known_dirs.read().await.contains(url) {
            return Ok(());
        }
        let resp = self
            .http
            .request(reqwest::Method::from_bytes(b"MKCOL").unwrap(), url)
            .basic_auth(&self.cfg.webdav_username, Some(&self.cfg.webdav_password))
            .send()
            .await
            .map_err(|e| format!("WebDAV MKCOL failed: {e}"))?;
        let c = resp.status().as_u16();
        if (200..300).contains(&c) || c == 405 || c == 301 {
            let mut guard = self.webdav_known_dirs.write().await;
            if guard.len() < 4096 {
                guard.insert(url.to_owned());
            }
            Ok(())
        } else if c == 409 {
            Ok(())
        } else {
            Err(format!("WebDAV MKCOL {url} failed with {c}"))
        }
    }

    pub async fn put_object(&self, rel_path: &str, bytes: &[u8]) -> Result<(), String> {
        match self.cfg.provider {
            CloudProvider::Gcs => {
                let tok = self.gcs_token.as_deref().ok_or("no gcs token")?;
                let url = format!(
                    "https://storage.googleapis.com/upload/storage/v1/b/{}/o?uploadType=media&name={}",
                    percent_encode_component(&self.cfg.gcs_bucket),
                    percent_encode_component(rel_path),
                );
                let resp = self
                    .http
                    .post(&url)
                    .bearer_auth(tok)
                    .header("Content-Type", "application/octet-stream")
                    .body(bytes.to_vec())
                    .send()
                    .await
                    .map_err(|e| format!("GCS upload failed: {e}"))?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let raw = read_response_bytes_capped(resp, 64 * 1024, "GCS upload error")
                        .await
                        .unwrap_or_default();
                    let t = String::from_utf8_lossy(&raw);
                    return Err(format!("GCS upload error {st}: {}", trunc_err_body(&t)));
                }
            }
            CloudProvider::Gdrive => {
                let filename = rel_path.rsplit('/').next().unwrap_or(rel_path);
                let folder = if rel_path.contains("/snapshots/") || rel_path.starts_with("snapshots/") {
                    self.gdrive_snaps_folder.as_deref().ok_or("missing snapshots folder")?
                } else {
                    self.gdrive_chunks_folder.as_deref().ok_or("missing chunks folder")?
                };
                self.gdrive_upload_file(folder, filename, bytes).await?;
            }
            CloudProvider::S3 => {
                let (host, path, full_url) = s3_url_parts(&self.cfg, rel_path, "")?;
                let hdrs = sign_s3_v4_headers(
                    "PUT",
                    &host,
                    &path,
                    "",
                    bytes,
                    &self.cfg.s3_region,
                    &self.cfg.s3_access_key_id,
                    &self.cfg.s3_secret_access_key,
                    Utc::now(),
                );
                let mut req = self.http.put(&full_url).body(bytes.to_vec());
                for (k, v) in hdrs {
                    req = req.header(k, v);
                }
                let resp = req.send().await.map_err(|e| format!("S3 PUT failed: {e}"))?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let raw = read_response_bytes_capped(resp, 64 * 1024, "S3 PUT error")
                        .await
                        .unwrap_or_default();
                    let t = String::from_utf8_lossy(&raw);
                    return Err(format!("S3 PUT error {st}: {}", trunc_err_body(&t)));
                }
            }
            CloudProvider::Webdav => {
                let enc_rel = encode_webdav_rel_path(rel_path);
                if let Some((parent_rel, _)) = rel_path.trim_matches('/').rsplit_once('/') {
                    let _ = self.ensure_webdav_dir(parent_rel).await;
                }
                let full_url = format!("{}/{enc_rel}", self.cfg.webdav_url);
                let resp = self
                    .http
                    .put(&full_url)
                    .basic_auth(&self.cfg.webdav_username, Some(&self.cfg.webdav_password))
                    .body(bytes.to_vec())
                    .send()
                    .await
                    .map_err(|e| format!("WebDAV PUT failed: {e}"))?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let raw = read_response_bytes_capped(resp, 64 * 1024, "WebDAV PUT error")
                        .await
                        .unwrap_or_default();
                    let t = String::from_utf8_lossy(&raw);
                    return Err(format!("WebDAV PUT error {st}: {}", trunc_err_body(&t)));
                }
            }
        }
        Ok(())
    }

    pub async fn get_object(&self, rel_path: &str, gdrive_file_id: Option<&str>) -> Result<Vec<u8>, String> {
        match self.cfg.provider {
            CloudProvider::Gcs => {
                let tok = self.gcs_token.as_deref().ok_or("no gcs token")?;
                let url = format!(
                    "https://storage.googleapis.com/storage/v1/b/{}/o/{}?alt=media",
                    percent_encode_component(&self.cfg.gcs_bucket),
                    percent_encode_component(rel_path),
                );
                let resp = self
                    .http
                    .get(&url)
                    .bearer_auth(tok)
                    .send()
                    .await
                    .map_err(|e| format!("GCS GET failed: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("GCS GET error {}", resp.status()));
                }
                read_response_bytes_capped(resp, MAX_CLOUD_CHUNK_BYTES, "GCS GET").await
            }
            CloudProvider::Gdrive => {
                let tok = self.gdrive_token.as_deref().ok_or("no gdrive token")?;
                let fid = gdrive_file_id.ok_or("missing gdrive file id")?;
                let url = format!(
                    "https://www.googleapis.com/drive/v3/files/{}?alt=media",
                    percent_encode_component(fid)
                );
                let resp = self
                    .http
                    .get(&url)
                    .bearer_auth(tok)
                    .send()
                    .await
                    .map_err(|e| format!("Drive GET failed: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("Drive GET error {}", resp.status()));
                }
                read_response_bytes_capped(resp, MAX_CLOUD_CHUNK_BYTES, "Drive GET").await
            }
            CloudProvider::S3 => {
                let (host, path, full_url) = s3_url_parts(&self.cfg, rel_path, "")?;
                let hdrs = sign_s3_v4_headers(
                    "GET",
                    &host,
                    &path,
                    "",
                    b"",
                    &self.cfg.s3_region,
                    &self.cfg.s3_access_key_id,
                    &self.cfg.s3_secret_access_key,
                    Utc::now(),
                );
                let mut req = self.http.get(&full_url);
                for (k, v) in hdrs {
                    req = req.header(k, v);
                }
                let resp = req.send().await.map_err(|e| format!("S3 GET failed: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("S3 GET error {}", resp.status()));
                }
                read_response_bytes_capped(resp, MAX_CLOUD_CHUNK_BYTES, "S3 GET").await
            }
            CloudProvider::Webdav => {
                let full_url = format!("{}/{}", self.cfg.webdav_url, encode_webdav_rel_path(rel_path));
                let resp = self
                    .http
                    .get(&full_url)
                    .basic_auth(&self.cfg.webdav_username, Some(&self.cfg.webdav_password))
                    .send()
                    .await
                    .map_err(|e| format!("WebDAV GET failed: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("WebDAV GET error {}", resp.status()));
                }
                read_response_bytes_capped(resp, MAX_CLOUD_CHUNK_BYTES, "WebDAV GET").await
            }
        }
    }

    pub async fn delete_object(&self, rel_path: &str, gdrive_file_id: Option<&str>) -> Result<(), String> {
        match self.cfg.provider {
            CloudProvider::Gcs => {
                let tok = self.gcs_token.as_deref().ok_or("no gcs token")?;
                let url = format!(
                    "https://storage.googleapis.com/storage/v1/b/{}/o/{}",
                    percent_encode_component(&self.cfg.gcs_bucket),
                    percent_encode_component(rel_path),
                );
                let resp = self
                    .http
                    .delete(&url)
                    .bearer_auth(tok)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                if !resp.status().is_success() && resp.status().as_u16() != 404 {
                    return Err(format!("GCS delete error {}", resp.status()));
                }
            }
            CloudProvider::Gdrive => {
                if let Some(fid) = gdrive_file_id {
                    let tok = self.gdrive_token.as_deref().ok_or("no gdrive token")?;
                    let resp = self
                        .http
                        .delete(format!(
                            "https://www.googleapis.com/drive/v3/files/{}",
                            percent_encode_component(fid)
                        ))
                        .bearer_auth(tok)
                        .send()
                        .await
                        .map_err(|e| e.to_string())?;
                    if !resp.status().is_success() && resp.status().as_u16() != 404 {
                        return Err(format!("Drive delete error {}", resp.status()));
                    }
                }
            }
            CloudProvider::S3 => {
                let (host, path, full_url) = s3_url_parts(&self.cfg, rel_path, "")?;
                let hdrs = sign_s3_v4_headers(
                    "DELETE",
                    &host,
                    &path,
                    "",
                    b"",
                    &self.cfg.s3_region,
                    &self.cfg.s3_access_key_id,
                    &self.cfg.s3_secret_access_key,
                    Utc::now(),
                );
                let mut req = self.http.delete(&full_url);
                for (k, v) in hdrs {
                    req = req.header(k, v);
                }
                let resp = req.send().await.map_err(|e| e.to_string())?;
                if !resp.status().is_success() && resp.status().as_u16() != 404 {
                    return Err(format!("S3 delete error {}", resp.status()));
                }
            }
            CloudProvider::Webdav => {
                let full_url = format!("{}/{}", self.cfg.webdav_url, encode_webdav_rel_path(rel_path));
                let resp = self
                    .http
                    .delete(&full_url)
                    .basic_auth(&self.cfg.webdav_username, Some(&self.cfg.webdav_password))
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                if !resp.status().is_success() && resp.status().as_u16() != 404 {
                    return Err(format!("WebDAV delete error {}", resp.status()));
                }
            }
        }
        Ok(())
    }

    pub async fn list_snapshots(&self) -> Result<Vec<CloudSnapshotManifest>, String> {
        let pfx = snapshots_prefix(&self.cfg.prefix);
        let mut keys_and_ids: Vec<(String, Option<String>)> = Vec::new();
        match self.cfg.provider {
            CloudProvider::Gcs => {
                let tok = self.gcs_token.as_deref().ok_or("no gcs token")?;
                let mut page_token: Option<String> = None;
                let mut seen_tokens: HashSet<String> = HashSet::new();
                for page in 0..MAX_CLOUD_LIST_PAGES {
                    let mut url = format!(
                        "https://storage.googleapis.com/storage/v1/b/{}/o?prefix={}&fields=nextPageToken,items(name)",
                        percent_encode_component(&self.cfg.gcs_bucket),
                        percent_encode_component(&pfx),
                    );
                    if let Some(pt) = page_token.as_deref() {
                        url.push_str("&pageToken=");
                        url.push_str(&percent_encode_component(pt));
                    }
                    let resp = self
                        .http
                        .get(&url)
                        .bearer_auth(tok)
                        .send()
                        .await
                        .map_err(|e| format!("GCS list snapshots failed: {e}"))?;
                    if !resp.status().is_success() {
                        let st = resp.status();
                        let t = String::from_utf8_lossy(
                            &read_response_bytes_capped(resp, 64 * 1024, "GCS snapshots error")
                                .await
                                .unwrap_or_default(),
                        )
                        .into_owned();
                        return Err(format!("GCS snapshots list error {st}: {}", trunc_err_body(&t)));
                    }
                    let raw = read_response_bytes_capped(resp, MAX_CLOUD_LIST_BYTES, "GCS snapshots").await?;
                    let v: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                    if let Some(items) = v.get("items").and_then(|x| x.as_array()) {
                        for it in items {
                            if let Some(name) = it.get("name").and_then(|s| s.as_str())
                                && name.ends_with(".json")
                            {
                                keys_and_ids.push((name.to_owned(), None));
                            }
                        }
                    }
                    match v.get("nextPageToken").and_then(|s| s.as_str()) {
                        Some(nt) if !nt.is_empty() => {
                            if !seen_tokens.insert(nt.to_owned()) || page + 1 == MAX_CLOUD_LIST_PAGES {
                                return Err("GCS snapshots pagination cycle or limit exceeded".to_owned());
                            }
                            page_token = Some(nt.to_owned());
                        }
                        _ => break,
                    }
                }
            }
            CloudProvider::Gdrive => {
                let fid = self.gdrive_snaps_folder.as_deref().ok_or("missing snapshots folder")?;
                let files = self.gdrive_list_folder_files(fid).await?;
                for (name, id) in files {
                    if name.ends_with(".json") {
                        keys_and_ids.push((format!("{pfx}{name}"), Some(id)));
                    }
                }
            }
            CloudProvider::S3 => {
                let mut cont: Option<String> = None;
                let mut seen_tokens: HashSet<String> = HashSet::new();
                for page in 0..MAX_CLOUD_LIST_PAGES {
                    let query = if let Some(ct) = cont.as_deref() {
                        format!(
                            "continuation-token={}&list-type=2&prefix={}",
                            percent_encode_component(ct),
                            percent_encode_component(&pfx),
                        )
                    } else {
                        format!("list-type=2&prefix={}", percent_encode_component(&pfx))
                    };
                    let (host, path, full_url) = s3_url_parts(&self.cfg, "", &query)?;
                    let hdrs = sign_s3_v4_headers(
                        "GET",
                        &host,
                        &path,
                        &query,
                        b"",
                        &self.cfg.s3_region,
                        &self.cfg.s3_access_key_id,
                        &self.cfg.s3_secret_access_key,
                        Utc::now(),
                    );
                    let mut req = self.http.get(&full_url);
                    for (k, v) in hdrs {
                        req = req.header(k, v);
                    }
                    let resp = req.send().await.map_err(|e| format!("S3 list failed: {e}"))?;
                    let st = resp.status();
                    let raw = read_response_bytes_capped(resp, MAX_CLOUD_LIST_BYTES, "S3 snapshots").await?;
                    let xml = String::from_utf8_lossy(&raw);
                    if !st.is_success() {
                        return Err(format!("S3 snapshots list error {st}: {}", trunc_err_body(&xml)));
                    }
                    for k in extract_xml_tags(&xml, "Key") {
                        if k.ends_with(".json") {
                            keys_and_ids.push((k, None));
                        }
                    }
                    let truncated = extract_xml_tags(&xml, "IsTruncated")
                        .first()
                        .is_some_and(|s| s == "true");
                    if truncated {
                        cont = extract_xml_tags(&xml, "NextContinuationToken").into_iter().next();
                        match cont.as_deref() {
                            Some(ct) if !ct.is_empty() => {
                                if !seen_tokens.insert(ct.to_owned()) || page + 1 == MAX_CLOUD_LIST_PAGES {
                                    return Err("S3 snapshots pagination cycle or limit exceeded".to_owned());
                                }
                            }
                            _ => break,
                        }
                    } else {
                        break;
                    }
                }
            }
            CloudProvider::Webdav => {
                let base_snaps = self
                    .ensure_webdav_dir(&snapshots_prefix(&self.cfg.prefix))
                    .await;
                let resp = self
                    .http
                    .request(
                        reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
                        format!("{base_snaps}/"),
                    )
                    .basic_auth(&self.cfg.webdav_username, Some(&self.cfg.webdav_password))
                    .header("Depth", "1")
                    .send()
                    .await
                    .map_err(|e| format!("WebDAV PROPFIND failed: {e}"))?;
                let st = resp.status();
                let raw = read_response_bytes_capped(resp, MAX_CLOUD_LIST_BYTES, "WebDAV PROPFIND").await?;
                let body = String::from_utf8_lossy(&raw);
                if st.is_success() || st.as_u16() == 207 {
                    let mut seen = HashSet::new();
                    for href in extract_xml_tags(&body, "href") {
                        if let Some(fname) = href.rsplit('/').next()
                            && fname.ends_with(".json")
                            && seen.insert(fname.to_owned())
                        {
                            keys_and_ids.push((format!("{pfx}{fname}"), None));
                        }
                    }
                } else {
                    return Err(format!("WebDAV snapshots PROPFIND error {st}: {}", trunc_err_body(&body)));
                }
            }
        }

        let results: Vec<Result<Option<CloudSnapshotManifest>, String>> =
            futures_util::stream::iter(keys_and_ids)
                .map(|(rel, gid)| async move {
                    let raw = self.get_object(&rel, gid.as_deref()).await?;
                    match serde_json::from_slice::<CloudSnapshotManifest>(&raw) {
                        Ok(m) => Ok(Some(m)),
                        Err(e) => {
                            tracing::warn!(manifest = %rel, error = %e, "skipping corrupt cloud snapshot manifest");
                            Ok(None)
                        }
                    }
                })
                .buffer_unordered(4)
                .collect()
                .await;
        let mut snaps = Vec::with_capacity(results.len());
        for res in results {
            if let Some(m) = res? {
                snaps.push(m);
            }
        }
        snaps.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));
        Ok(snaps)
    }

    pub async fn get_snapshot_by_id(&self, id: &str) -> Result<(CloudSnapshotManifest, HashMap<String, String>), String> {
        validate_snapshot_id(id)?;
        let mut gdrive_map = HashMap::new();
        if self.cfg.provider == CloudProvider::Gdrive {
            if let Some(fid) = self.gdrive_chunks_folder.as_deref() {
                gdrive_map = self.gdrive_list_folder_files(fid).await?;
            }
            if let Some(sfid) = self.gdrive_snaps_folder.as_deref() {
                let sfiles = self.gdrive_list_folder_files(sfid).await?;
                if let Some(id_str) = sfiles.get(&format!("{id}.json")) {
                    let raw = self.get_object(&snapshot_rel_path(&self.cfg.prefix, id), Some(id_str)).await?;
                    let manifest: CloudSnapshotManifest =
                        serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                    return Ok((manifest, gdrive_map));
                }
                return Err("snapshot not found".to_owned());
            }
        }
        let raw = self.get_object(&snapshot_rel_path(&self.cfg.prefix, id), None).await?;
        let manifest: CloudSnapshotManifest = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        Ok((manifest, gdrive_map))
    }

    pub async fn delete_snapshot_by_id(&self, id: &str) -> Result<(), String> {
        validate_snapshot_id(id)?;
        let rel = snapshot_rel_path(&self.cfg.prefix, id);
        if self.cfg.provider == CloudProvider::Gdrive
            && let Some(sfid) = self.gdrive_snaps_folder.as_deref()
        {
            let sfiles = self.gdrive_list_folder_files(sfid).await?;
            let fid = sfiles.get(&format!("{id}.json")).map(String::as_str);
            return self.delete_object(&rel, fid).await;
        }
        self.delete_object(&rel, None).await
    }

    pub async fn verify_snapshot(
        &self,
        id: &str,
        encryption_key: Option<&str>,
    ) -> Result<(usize, u64), String> {
        let (snap, gmap) = self.get_snapshot_by_id(id).await?;
        validate_manifest(&snap)?;
        check_snapshot_key(&snap, encryption_key)?;

        let mut total_bytes = 0u64;
        let mut stream_hasher = Sha256::new();
        for (idx, hash) in snap.chunks.iter().enumerate() {
            let cref = manifest_chunk_ref(&snap, idx);
            let rel = chunk_rel_path_for_ref(&self.cfg.prefix, cref)?;
            let gid = gmap.get(&format!("{cref}.bin")).map(String::as_str);
            let blob = self.get_object(&rel, gid).await?;
            let is_enc = snap.encrypted;
            let key_owned = encryption_key.map(str::to_owned);
            let mut hasher = stream_hasher;
            let (next_hasher, raw_len, got) = tokio::task::spawn_blocking(
                move || -> Result<(Sha256, u64, String), String> {
                    let raw = decode_chunk_strict(&blob, is_enc, key_owned.as_deref())?;
                    let got = sha256_hex(&raw);
                    hasher.update(&raw);
                    Ok((hasher, raw.len() as u64, got))
                },
            )
            .await
            .map_err(|e| format!("chunk verify worker failed: {e}"))??;
            if got != *hash {
                return Err(format!("chunk {hash} hash mismatch (got {got})"));
            }
            stream_hasher = next_hasher;
            total_bytes += raw_len;
        }
        if total_bytes != snap.total_raw_bytes {
            return Err(format!(
                "snapshot {} byte count mismatch: expected {} bytes, verified {} bytes",
                snap.id, snap.total_raw_bytes, total_bytes
            ));
        }
        if let Some(expected_sha) = snap.total_sha256.as_deref() {
            let got_sha = hex_encode(&stream_hasher.finalize());
            if got_sha != expected_sha {
                return Err(format!(
                    "snapshot {} full stream digest mismatch: expected {expected_sha}, got {got_sha}",
                    snap.id
                ));
            }
        }
        Ok((snap.chunks.len(), total_bytes))
    }

    pub async fn prune_unreferenced_chunks(&self) -> Result<(usize, usize), String> {
        let snaps = self.list_snapshots().await?;
        let mut referenced: HashSet<String> = HashSet::new();
        for s in &snaps {
            validate_manifest(s).map_err(|e| {
                format!(
                    "aborting chunk prune because snapshot {} has invalid manifest: {e}",
                    s.id
                )
            })?;
            for idx in 0..s.chunks.len() {
                referenced.insert(manifest_chunk_ref(s, idx).to_owned());
            }
        }
        let mut deleted = 0usize;
        if self.cfg.provider == CloudProvider::Gdrive {
            let fid = self.gdrive_chunks_folder.as_deref().ok_or("missing chunks folder")?;
            let files = self.gdrive_list_folder_files(fid).await?;
            for (name, id) in files {
                if let Some(cref) = name.strip_suffix(".bin")
                    && is_valid_chunk_ref(cref)
                    && !referenced.contains(cref)
                {
                    let rel = chunk_rel_path_for_ref(&self.cfg.prefix, cref)?;
                    self.delete_object(&rel, Some(&id)).await?;
                    deleted += 1;
                }
            }
        } else {
            let existing = self.list_existing_chunks().await?;
            for cref in existing {
                if is_valid_chunk_ref(&cref) && !referenced.contains(&cref) {
                    let rel = chunk_rel_path_for_ref(&self.cfg.prefix, &cref)?;
                    self.delete_object(&rel, None).await?;
                    deleted += 1;
                }
            }
        }
        Ok((deleted, referenced.len()))
    }
}
