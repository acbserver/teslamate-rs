use std::collections::HashSet;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Arc;

use chrono::Utc;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tm_db::DbConfig;

use crate::backup::{apply_pg_env, resolve_pg_dump_bin};

use super::chunking::{
    chunk_rel_path_for_ref, chunk_storage_ref, compute_key_id, encode_chunk, hex_encode,
    sha256_hex, stream_fastcdc_chunks,
};
use super::config::{
    CloudBackupProgress, CloudSnapshotManifest, snapshot_rel_path,
};
use super::storage::RemoteStorage;

#[allow(clippy::too_many_arguments)]
pub(super) async fn upload_snapshot_from_rx(
    storage: &RemoteStorage,
    mut rx: tokio::sync::mpsc::Receiver<Result<(String, Vec<u8>), String>>,
    snap_id: String,
    encrypt: bool,
    enc_key_opt: Option<&str>,
    schema_version: Option<i64>,
    mut existing: HashSet<String>,
    progress: &Arc<RwLock<CloudBackupProgress>>,
) -> Result<CloudSnapshotManifest, String> {
    let key_id = enc_key_opt.map(compute_key_id);
    let mut chunk_hashes = Vec::new();
    let mut chunk_refs = Vec::new();
    let mut stream_hasher = Sha256::new();
    let mut total_raw_bytes = 0u64;
    let mut uploaded_bytes = 0u64;
    let mut uploaded_chunks = 0usize;
    let mut reused_chunks = 0usize;

    while let Some(item) = rx.recv().await {
        let (hash, raw_chunk) = item?;
        total_raw_bytes += raw_chunk.len() as u64;
        chunk_hashes.push(hash.clone());

        let cref = chunk_storage_ref(&hash, enc_key_opt);
        chunk_refs.push(cref.clone());

        if existing.contains(&cref) {
            let mut hasher = stream_hasher;
            stream_hasher = tokio::task::spawn_blocking(move || {
                hasher.update(&raw_chunk);
                hasher
            })
            .await
            .map_err(|e| format!("chunk hash worker failed: {e}"))?;
            reused_chunks += 1;
        } else {
            let key_owned = enc_key_opt.map(str::to_owned);
            let chunk_for_enc = raw_chunk;
            let mut hasher = stream_hasher;
            let (next_hasher, enc_res) = tokio::task::spawn_blocking(move || {
                hasher.update(&chunk_for_enc);
                let enc = encode_chunk(&chunk_for_enc, key_owned.as_deref());
                (hasher, enc)
            })
            .await
            .map_err(|e| format!("chunk encode worker failed: {e}"))?;
            stream_hasher = next_hasher;
            let encoded = enc_res?;
            let rel = chunk_rel_path_for_ref(&storage.cfg.prefix, &cref)?;
            storage.put_object(&rel, &encoded).await?;
            uploaded_bytes += encoded.len() as u64;
            uploaded_chunks += 1;
            existing.insert(cref);
        }

        let tot = chunk_hashes.len();
        let dedup_pct = if tot > 0 {
            ((reused_chunks as f64 / tot as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let mut p = progress.write().await;
        p.chunks_total = tot;
        p.chunks_uploaded = uploaded_chunks;
        p.chunks_reused = reused_chunks;
        p.bytes_uploaded = uploaded_bytes;
        p.total_raw_bytes = total_raw_bytes;
        p.dedup_pct = dedup_pct;
    }

    let tot = chunk_hashes.len();
    if tot == 0 || total_raw_bytes == 0 {
        return Err("pg_dump produced 0 bytes; refusing to upload empty cloud snapshot".to_owned());
    }
    let dedup_pct = if tot > 0 {
        ((reused_chunks as f64 / tot as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    let manifest = CloudSnapshotManifest {
        id: snap_id,
        created_at: Utc::now().to_rfc3339(),
        schema_version,
        encrypted: encrypt,
        total_raw_bytes,
        uploaded_bytes,
        total_chunks: tot,
        uploaded_chunks,
        reused_chunks,
        dedup_pct,
        chunks: chunk_hashes,
        manifest_version: 2,
        chunk_format: Some(if encrypt {
            "aes256gcm-gz-v1".to_owned()
        } else {
            "plain-gz-v1".to_owned()
        }),
        key_id,
        chunk_refs,
        total_sha256: Some(hex_encode(&stream_hasher.finalize())),
    };

    let m_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    storage
        .put_object(&snapshot_rel_path(&storage.cfg.prefix, &manifest.id), &m_bytes)
        .await?;

    {
        let mut p = progress.write().await;
        p.running = false;
        p.phase = "completed".to_owned();
        p.message = Some(format!(
            "Snapshot {} finished: {} chunks ({} reused, {} uploaded, {:.1}% dedup, {:.2} MB uploaded)",
            manifest.id,
            tot,
            reused_chunks,
            uploaded_chunks,
            dedup_pct,
            uploaded_bytes as f64 / (1024.0 * 1024.0)
        ));
    }

    Ok(manifest)
}

/// Execute an incremental `pg_dump` snapshot via FastCDC deduplication onto `RemoteStorage`.
pub async fn run_incremental_cloud_backup(
    storage: Arc<RemoteStorage>,
    db: DbConfig,
    pg_dump_override: Option<String>,
    encrypt: bool,
    encryption_key: Option<String>,
    schema_version: Option<i64>,
    progress: Arc<RwLock<CloudBackupProgress>>,
) -> Result<CloudSnapshotManifest, String> {
    {
        let mut p = progress.write().await;
        *p = CloudBackupProgress {
            running: true,
            phase: "indexing remote chunks".to_owned(),
            message: Some("Listing existing remote deduplication index…".to_owned()),
            ..Default::default()
        };
    }

    let enc_key_opt = if encrypt {
        let k = encryption_key
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "ENCRYPTION_KEY is not set; disable chunk encryption or set ENCRYPTION_KEY".to_owned())?;
        Some(k.to_owned())
    } else {
        None
    };

    let existing = storage.list_existing_chunks().await?;
    let pg_dump = tokio::task::spawn_blocking(move || resolve_pg_dump_bin(pg_dump_override.as_deref()))
        .await
        .map_err(|e| format!("pg_dump resolver join failed: {e}"))?
        .ok_or_else(|| "pg_dump executable not found".to_owned())?;

    {
        let mut p = progress.write().await;
        p.phase = "streaming & uploading delta chunks".to_owned();
        p.message = Some(format!("Indexed {} existing remote chunks; streaming pg_dump…", existing.len()));
    }

    let mut cmd = Command::new(pg_dump);
    cmd.arg("--no-owner")
        .arg("--no-privileges")
        .arg("--format=plain")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_pg_env(&mut cmd, &db);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start pg_dump: {e}"))?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("failed to capture pg_dump stdout".to_owned());
    };
    let stderr_thread = child.stderr.take().map(|mut se| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = (&mut se).take(64 * 1024).read_to_end(&mut buf);
            // Drain remaining stderr to EOF so verbose pg_dump notices never trigger SIGPIPE.
            let _ = std::io::copy(&mut se, &mut std::io::sink());
            String::from_utf8_lossy(&buf).into_owned()
        })
    });

    // Stream chunks synchronously through a bounded mpsc(4) so FastCDC stays <= 4 MB RAM
    // while async HTTP uploads overlap cleanly!
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<(String, Vec<u8>), String>>(4);
    let chunker = tokio::task::spawn_blocking(move || {
        let res = stream_fastcdc_chunks(stdout, |chunk| {
            let hash = sha256_hex(chunk);
            tx.blocking_send(Ok((hash, chunk.to_vec())))
                .map_err(|_| "chunk consumer dropped".to_owned())
        });
        if let Err(e) = &res {
            let _ = tx.blocking_send(Err(e.clone()));
            let _ = child.kill();
        }
        let status_res = child.wait();
        let err_buf = stderr_thread
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        match status_res {
            Ok(status) if !status.success() && res.is_ok() => {
                let _ = tx.blocking_send(Err(format!("pg_dump exited {status}: {}", err_buf.trim())));
            }
            Err(e) if res.is_ok() => {
                let _ = tx.blocking_send(Err(format!("pg_dump wait error: {e}")));
            }
            _ => {}
        }
    });

    let stamp = Utc::now().format("%Y%m%d-%H%M%S");
    let up_res = upload_snapshot_from_rx(
        &storage,
        rx,
        format!("snap-{stamp}"),
        encrypt,
        enc_key_opt.as_deref(),
        schema_version,
        existing,
        &progress,
    )
    .await;

    chunker
        .await
        .map_err(|e| format!("chunker task join error: {e}"))?;

    up_res
}
