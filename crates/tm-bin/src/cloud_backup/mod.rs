pub mod chunking;
pub mod config;
pub mod runner;
pub mod storage;

pub use chunking::{
    check_snapshot_key, chunk_rel_path_for_ref, decode_chunk_strict, is_valid_chunk_hash,
    manifest_chunk_ref, sha256_hex, validate_manifest,
};
pub use config::{
    CloudBackupConfig, CloudBackupConfigPatch, CloudBackupProgress, CloudSnapshotManifest,
    MaskedCloudBackupConfig, load_config, save_config, validate_snapshot_id,
};
pub use runner::run_incremental_cloud_backup;
pub use storage::RemoteStorage;

#[cfg(test)]
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use chrono::Utc;
#[cfg(test)]
use reqwest::Client;
#[cfg(test)]
use tokio::sync::RwLock;
#[cfg(test)]
use chunking::{
    CDC_MAX, MAGIC_ENC_GZ, MAGIC_PLAIN_GZ, chunk_storage_ref, compute_key_id, decode_chunk,
    encode_chunk, stream_fastcdc_chunks,
};
#[cfg(test)]
use config::{CloudProvider, snapshot_rel_path};
#[cfg(test)]
use runner::upload_snapshot_from_rx;
#[cfg(test)]
use storage::{encode_webdav_rel_path, sign_s3_v4_headers};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fastcdc_is_deterministic_and_deduplicates_appended_sql() {
        let mut dump_v1 = Vec::with_capacity(4 * 1024 * 1024);
        for i in 0..80_000u32 {
            dump_v1.extend_from_slice(
                format!("INSERT INTO positions VALUES ({i}, 31.2304, 121.4737, 80, 21.5);\n")
                    .as_bytes(),
            );
        }

        let mut chunks_v1 = Vec::new();
        stream_fastcdc_chunks(dump_v1.as_slice(), |c| {
            chunks_v1.push((sha256_hex(c), c.to_vec()));
            Ok(())
        })
        .unwrap();
        assert!(chunks_v1.len() >= 4, "expected >=4 CDC chunks");

        // Append 100 new rows -> tail changes, but prefix chunks must dedup cleanly
        let mut dump_v2 = dump_v1.clone();
        for i in 80_000..80_100u32 {
            dump_v2.extend_from_slice(
                format!("INSERT INTO positions VALUES ({i}, 31.2399, 121.4810, 79, 22.0);\n")
                    .as_bytes(),
            );
        }

        let existing: HashSet<String> = chunks_v1.iter().map(|(h, _)| h.clone()).collect();
        let mut v2_hashes = Vec::new();
        let mut reused = 0usize;
        let mut reassembled = Vec::new();
        stream_fastcdc_chunks(dump_v2.as_slice(), |c| {
            let h = sha256_hex(c);
            if existing.contains(&h) {
                reused += 1;
            }
            v2_hashes.push(h);
            reassembled.extend_from_slice(c);
            Ok(())
        })
        .unwrap();

        assert_eq!(reassembled, dump_v2);
        let dedup_ratio = reused as f64 / v2_hashes.len() as f64;
        assert!(
            dedup_ratio > 0.75,
            "expected high FastCDC dedup on append, got {reused}/{} ({:.1}%)",
            v2_hashes.len(),
            dedup_ratio * 100.0
        );
    }

    #[test]
    fn chunk_encode_decode_roundtrip_plaintext_and_encrypted() {
        let payload = b"CREATE TABLE test (id int);\nINSERT INTO test VALUES (1),(2);\n";
        let plain_blob = encode_chunk(payload, None).unwrap();
        assert_eq!(plain_blob[0], MAGIC_PLAIN_GZ);
        assert_eq!(decode_chunk(&plain_blob, None).unwrap(), payload);

        let enc_blob = encode_chunk(payload, Some("my-secret-key")).unwrap();
        assert_eq!(enc_blob[0], MAGIC_ENC_GZ);
        assert_eq!(decode_chunk(&enc_blob, Some("my-secret-key")).unwrap(), payload);
        assert!(decode_chunk(&enc_blob, Some("wrong-key")).is_err());
        assert!(decode_chunk(&enc_blob, None).is_err());
    }

    #[test]
    fn config_mask_preserves_existing_secrets() {
        let mut cfg = CloudBackupConfig {
            provider: CloudProvider::S3,
            s3_bucket: "tm-bak".into(),
            s3_access_key_id: "AKIA123".into(),
            s3_secret_access_key: "super-secret-key".into(),
            ..Default::default()
        };
        let masked = cfg.to_masked();
        assert!(masked.has_s3_secret_access_key);

        // Blank secret in patch must keep existing secret
        cfg.apply_patch(CloudBackupConfigPatch {
            s3_bucket: Some("tm-bak-2".into()),
            s3_secret_access_key: Some(String::new()),
            ..Default::default()
        });
        assert_eq!(cfg.s3_bucket, "tm-bak-2");
        assert_eq!(cfg.s3_secret_access_key, "super-secret-key");
    }

    #[test]
    fn aws_sigv4_produces_expected_format() {
        let dt = chrono::DateTime::parse_from_rfc3339("2026-12-16T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let hdrs = sign_s3_v4_headers(
            "GET",
            "s3.us-east-1.amazonaws.com",
            "/my-bucket/",
            "list-type=2&prefix=teslamate/",
            b"",
            "us-east-1",
            "AKIAEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            dt,
        );
        assert_eq!(hdrs[0].1, "20261216T040000Z");
        assert!(hdrs[2].1.starts_with("AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/20261216/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="));
    }

    #[test]
    fn manifest_validation_and_chunk_namespace_isolation() {
        let raw = b"hello world";
        let h = sha256_hex(raw);

        // Strict decode rejects mode mismatch
        let plain_blob = encode_chunk(raw, None).unwrap();
        let enc_blob = encode_chunk(raw, Some("key-A")).unwrap();
        assert!(decode_chunk_strict(&plain_blob, true, Some("key-A")).is_err());
        assert!(decode_chunk_strict(&enc_blob, false, None).is_err());
        assert_eq!(decode_chunk_strict(&plain_blob, false, None).unwrap(), raw);
        assert_eq!(decode_chunk_strict(&enc_blob, true, Some("key-A")).unwrap(), raw);

        // Distinct storage refs & paths for plain, key A, key B, and legacy v1
        let ref_plain = chunk_storage_ref(&h, None);
        let ref_a = chunk_storage_ref(&h, Some("key-A"));
        let ref_b = chunk_storage_ref(&h, Some("key-B"));
        assert_ne!(ref_plain, ref_a);
        assert_ne!(ref_a, ref_b);
        assert_ne!(
            chunk_rel_path_for_ref("bak", &ref_plain).unwrap(),
            chunk_rel_path_for_ref("bak", &ref_a).unwrap()
        );
        assert_eq!(
            chunk_rel_path_for_ref("", &h).unwrap(),
            format!("chunks/{}/{h}.bin", &h[..2])
        );
        assert_eq!(
            encode_webdav_rel_path("nas/tm+bak%1/特斯拉/snapshots/snap-1.json"),
            "nas/tm%2Bbak%251/%E7%89%B9%E6%96%AF%E6%8B%89/snapshots/snap-1.json"
        );

        // Reject missing chunks when total_chunks == 1 / total_raw_bytes == 11
        let mut bad = CloudSnapshotManifest {
            id: "snap-test".into(),
            created_at: "2026-12-18T00:00:00Z".into(),
            schema_version: None,
            encrypted: false,
            total_raw_bytes: 11,
            uploaded_bytes: 32,
            total_chunks: 1,
            uploaded_chunks: 1,
            reused_chunks: 0,
            dedup_pct: 0.0,
            chunks: vec![],
            manifest_version: 2,
            chunk_format: Some("plain-gz-v1".into()),
            key_id: None,
            chunk_refs: vec![],
            total_sha256: Some(h.clone()),
        };
        assert!(validate_manifest(&bad).is_err());

        // Reject total_raw_bytes > 0 with total_chunks == 0
        bad.total_chunks = 0;
        assert!(validate_manifest(&bad).is_err());

        // Reject plaintext chunk_ref inside encrypted manifest
        bad.total_chunks = 1;
        bad.chunks = vec![h.clone()];
        bad.encrypted = true;
        bad.key_id = Some(compute_key_id("key-A"));
        bad.chunk_refs = vec![ref_plain];
        assert!(validate_manifest(&bad).is_err());

        // Reject unsupported manifest_version
        bad.chunk_refs = vec![ref_a];
        bad.manifest_version = 99;
        assert!(validate_manifest(&bad).is_err());
    }

    async fn run_stream_backup_with_id(
        storage: &RemoteStorage,
        bytes: &[u8],
        snap_id: &str,
        encrypt: bool,
        encryption_key: Option<&str>,
    ) -> Result<CloudSnapshotManifest, String> {
        let existing = storage.list_existing_chunks().await?;
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let data = bytes.to_vec();
        let chunker = tokio::task::spawn_blocking(move || {
            stream_fastcdc_chunks(data.as_slice(), |c| {
                tx.blocking_send(Ok((sha256_hex(c), c.to_vec())))
                    .map_err(|_| "drop".to_owned())
            })
        });
        let progress = Arc::new(RwLock::new(CloudBackupProgress::default()));
        let res = upload_snapshot_from_rx(
            storage,
            rx,
            snap_id.to_owned(),
            encrypt,
            encryption_key,
            Some(109),
            existing,
            &progress,
        )
        .await;
        chunker.await.unwrap().unwrap();
        res
    }

    #[tokio::test]
    async fn webdav_encryption_isolation_key_rotation_and_tamper_checks() {
        use axum::body::Bytes;
        use axum::extract::{Path as AxumPath, Request, State as AxumState};
        use axum::http::{Method, StatusCode};
        use axum::response::{IntoResponse, Response};
        use axum::routing::any;

        #[derive(Clone, Default)]
        struct MemDav {
            files: Arc<tokio::sync::RwLock<HashMap<String, Vec<u8>>>>,
        }

        async fn dav_handler(
            AxumState(st): AxumState<MemDav>,
            AxumPath(path): AxumPath<String>,
            req: Request,
        ) -> Response {
            let method = req.method().clone();
            let norm = path.trim_matches('/').to_owned();
            if method == Method::from_bytes(b"MKCOL").unwrap() {
                return StatusCode::CREATED.into_response();
            }
            if method == Method::PUT {
                let body = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
                    .await
                    .unwrap_or_default();
                st.files.write().await.insert(norm, body.to_vec());
                return StatusCode::CREATED.into_response();
            }
            if method == Method::GET {
                if let Some(bytes) = st.files.read().await.get(&norm).cloned() {
                    return (StatusCode::OK, Bytes::from(bytes)).into_response();
                }
                return StatusCode::NOT_FOUND.into_response();
            }
            if method == Method::DELETE {
                if st.files.write().await.remove(&norm).is_some() {
                    return StatusCode::NO_CONTENT.into_response();
                }
                return StatusCode::NOT_FOUND.into_response();
            }
            if method == Method::from_bytes(b"PROPFIND").unwrap() {
                let files = st.files.read().await;
                let prefix = if norm.is_empty() {
                    String::new()
                } else {
                    format!("{norm}/")
                };
                let mut xml = String::from(r#"<?xml version="1.0" encoding="utf-8"?><multistatus>"#);
                for k in files.keys() {
                    if k.starts_with(&prefix) {
                        xml.push_str(&format!("<response><href>/{k}</href></response>"));
                    }
                }
                xml.push_str("</multistatus>");
                return (StatusCode::from_u16(207).unwrap(), xml).into_response();
            }
            StatusCode::METHOD_NOT_ALLOWED.into_response()
        }

        let dav = MemDav::default();
        let app = axum::Router::new()
            .route("/{*path}", any(dav_handler))
            .with_state(dav.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cfg = CloudBackupConfig {
            provider: CloudProvider::Webdav,
            prefix: "tm-test".into(),
            webdav_url: format!("http://{addr}"),
            webdav_username: "u".into(),
            webdav_password: "p".into(),
            ..Default::default()
        };
        let storage = RemoteStorage::connect(Client::new(), cfg).await.unwrap();

        let payload = b"hello world";
        // 1. Plaintext backup
        let m_plain = run_stream_backup_with_id(&storage, payload, "snap-plain", false, None)
            .await
            .unwrap();
        assert_eq!(m_plain.uploaded_chunks, 1);
        assert_eq!(m_plain.reused_chunks, 0);

        // 2. Encrypted backup with identical 11-byte content must NOT reuse plaintext chunk!
        let m_enc_a = run_stream_backup_with_id(&storage, payload, "snap-enc-a", true, Some("key-A"))
            .await
            .unwrap();
        assert_eq!(m_enc_a.uploaded_chunks, 1);
        assert_eq!(m_enc_a.reused_chunks, 0);
        assert!(storage.verify_snapshot("snap-enc-a", None).await.is_err());
        assert!(storage.verify_snapshot("snap-enc-a", Some("key-B")).await.is_err());
        assert_eq!(
            storage.verify_snapshot("snap-enc-a", Some("key-A")).await.unwrap(),
            (1, 11)
        );
        // Plaintext snapshot remains readable
        assert_eq!(
            storage.verify_snapshot("snap-plain", None).await.unwrap(),
            (1, 11)
        );

        // 3. Rotate to key B: must upload a new chunk and both A & B remain independently verifiable
        let m_enc_b = run_stream_backup_with_id(&storage, payload, "snap-enc-b", true, Some("key-B"))
            .await
            .unwrap();
        assert_eq!(m_enc_b.uploaded_chunks, 1);
        assert_eq!(m_enc_b.reused_chunks, 0);
        assert_eq!(
            storage.verify_snapshot("snap-enc-b", Some("key-B")).await.unwrap(),
            (1, 11)
        );
        assert_eq!(
            storage.verify_snapshot("snap-enc-a", Some("key-A")).await.unwrap(),
            (1, 11)
        );

        // 4. Multi-chunk reorder/duplicate detection via total_sha256
        let mut two_chunks = vec![0x41u8; CDC_MAX + 64];
        two_chunks[CDC_MAX..].fill(0x42);
        let m_multi = run_stream_backup_with_id(&storage, &two_chunks, "snap-multi", false, None)
            .await
            .unwrap();
        assert!(m_multi.total_chunks >= 2);
        let mut reordered = m_multi.clone();
        reordered.id = "snap-reordered".into();
        reordered.chunks.swap(0, 1);
        reordered.chunk_refs.swap(0, 1);
        storage
            .put_object(
                &snapshot_rel_path("tm-test", "snap-reordered"),
                &serde_json::to_vec(&reordered).unwrap(),
            )
            .await
            .unwrap();
        assert!(storage.verify_snapshot("snap-reordered", None).await.is_err());
        storage.delete_snapshot_by_id("snap-reordered").await.unwrap();

        let mut dup = m_multi.clone();
        dup.id = "snap-dup".into();
        dup.chunks[1] = dup.chunks[0].clone();
        dup.chunk_refs[1] = dup.chunk_refs[0].clone();
        storage
            .put_object(
                &snapshot_rel_path("tm-test", "snap-dup"),
                &serde_json::to_vec(&dup).unwrap(),
            )
            .await
            .unwrap();
        assert!(storage.verify_snapshot("snap-dup", None).await.is_err());
        storage.delete_snapshot_by_id("snap-dup").await.unwrap();

        // 5. Tamper manifest (empty chunks while total_chunks == 1): verify fails AND prune aborts safely!
        let mut tampered = m_plain.clone();
        tampered.id = "snap-tampered".into();
        tampered.chunks.clear();
        tampered.chunk_refs.clear();
        storage
            .put_object(
                &snapshot_rel_path("tm-test", "snap-tampered"),
                &serde_json::to_vec(&tampered).unwrap(),
            )
            .await
            .unwrap();
        assert!(storage.verify_snapshot("snap-tampered", None).await.is_err());
        let file_count_before = dav.files.read().await.len();
        assert!(storage.prune_unreferenced_chunks().await.is_err());
        assert_eq!(dav.files.read().await.len(), file_count_before);

        srv.abort();
    }

    #[tokio::test]
    async fn blocks_alibaba_metadata_ip() {
        let cfg = CloudBackupConfig {
            provider: CloudProvider::Webdav,
            webdav_url: format!("{}://{}/dav", "https", "100.100.100.200"),
            ..Default::default()
        };
        let err = RemoteStorage::connect(reqwest::Client::new(), cfg).await.err().unwrap_or_default();
        assert!(err.contains("disallowed"), "100.100.100.200 must be blocked: {err}");
    }
}
