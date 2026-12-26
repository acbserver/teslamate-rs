use std::io::{Read, Write};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use rand::RngCore;
use sha2::{Digest, Sha256};

use super::config::CloudSnapshotManifest;

#[cfg_attr(not(test), allow(dead_code))]
pub(super) const MAGIC_PLAIN_GZ: u8 = 0x00;
#[cfg_attr(not(test), allow(dead_code))]
pub(super) const MAGIC_ENC_GZ: u8 = 0x01;

// FastCDC parameters (64-bit Gear rolling hash)
const CDC_MIN: usize = 128 * 1024;
const CDC_AVG: usize = 512 * 1024;
#[cfg_attr(not(test), allow(dead_code))]
pub(super) const CDC_MAX: usize = 2 * 1024 * 1024;
const CDC_MASK_S: u64 = 0x0000_d930_0353_0000; // ~20 bits -> used below CDC_AVG
const CDC_MASK_L: u64 = 0x0000_0930_0351_0000; // ~16 bits -> used >= CDC_AVG

const GEAR_TABLE: [u64; 256] = make_gear_table();

const fn make_gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut i = 0usize;
    let mut z: u64 = 0x9e37_79b9_7f4a_7c15;
    while i < 256 {
        z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = z;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[i] = x ^ (x >> 31);
        i += 1;
    }
    table
}

/// Find the next content-defined chunk boundary inside `buf` using FastCDC.
pub fn find_cdc_boundary(buf: &[u8]) -> usize {
    let n = buf.len();
    if n <= CDC_MIN {
        return n;
    }
    let limit = n.min(CDC_MAX);
    let mid = limit.min(CDC_AVG);
    let mut fp: u64 = 0;
    let mut i = CDC_MIN;
    while i < mid {
        fp = (fp << 1).wrapping_add(GEAR_TABLE[buf[i] as usize]);
        if (fp & CDC_MASK_S) == 0 {
            return i;
        }
        i += 1;
    }
    while i < limit {
        fp = (fp << 1).wrapping_add(GEAR_TABLE[buf[i] as usize]);
        if (fp & CDC_MASK_L) == 0 {
            return i;
        }
        i += 1;
    }
    limit
}

/// Stream a `Read` source into deterministic FastCDC chunks with bounded memory (~2 MB buffer).
pub fn stream_fastcdc_chunks<R: Read, F>(mut reader: R, mut on_chunk: F) -> Result<(), String>
where
    F: FnMut(&[u8]) -> Result<(), String>,
{
    let mut buf = Vec::with_capacity(CDC_MAX + 64 * 1024);
    let mut tmp = vec![0u8; 64 * 1024];
    let mut eof = false;

    loop {
        while !eof && buf.len() < CDC_MAX {
            match reader.read(&mut tmp) {
                Ok(0) => eof = true,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) => return Err(format!("stream read error: {e}")),
            }
        }
        if buf.is_empty() {
            break;
        }
        let cut = if eof && buf.len() <= CDC_MAX {
            if buf.len() <= CDC_MIN {
                buf.len()
            } else {
                find_cdc_boundary(&buf)
            }
        } else {
            find_cdc_boundary(&buf)
        };
        on_chunk(&buf[..cut])?;
        buf.drain(..cut);
    }
    Ok(())
}

pub fn is_valid_chunk_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_key_id(kid: &str) -> bool {
    kid.len() == 16 && kid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn compute_key_id(encryption_key: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"tm-cloud-keyid-v1:");
    h.update(encryption_key.as_bytes());
    hex_encode(&h.finalize()[..8])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChunkRefPolicy<'a> {
    Legacy(&'a str),
    Plain(&'a str),
    Encrypted { key_id: &'a str, hash: &'a str },
}

pub fn parse_chunk_ref(cref: &str) -> Option<ChunkRefPolicy<'_>> {
    if is_valid_chunk_hash(cref) {
        return Some(ChunkRefPolicy::Legacy(cref));
    }
    if let Some(h) = cref.strip_prefix("plain__")
        && is_valid_chunk_hash(h)
    {
        return Some(ChunkRefPolicy::Plain(h));
    }
    if let Some(rest) = cref.strip_prefix("enc-")
        && let Some((kid, h)) = rest.split_once("__")
        && is_valid_key_id(kid)
        && is_valid_chunk_hash(h)
    {
        return Some(ChunkRefPolicy::Encrypted {
            key_id: kid,
            hash: h,
        });
    }
    None
}

pub fn is_valid_chunk_ref(cref: &str) -> bool {
    parse_chunk_ref(cref).is_some()
}

pub fn chunk_storage_ref(plain_hash: &str, encryption_key: Option<&str>) -> String {
    match encryption_key {
        Some(k) => format!("enc-{}__{plain_hash}", compute_key_id(k)),
        None => format!("plain__{plain_hash}"),
    }
}

pub fn chunk_rel_path_for_ref(prefix: &str, cref: &str) -> Result<String, String> {
    let inner = match parse_chunk_ref(cref) {
        Some(ChunkRefPolicy::Legacy(h)) => {
            let shard = &h[..2];
            format!("chunks/{shard}/{h}.bin")
        }
        Some(ChunkRefPolicy::Plain(h)) => {
            let shard = &h[..2];
            format!("chunks/plain/{shard}/{cref}.bin")
        }
        Some(ChunkRefPolicy::Encrypted { key_id, hash }) => {
            let shard = &hash[..2];
            format!("chunks/enc-{key_id}/{shard}/{cref}.bin")
        }
        None => return Err(format!("invalid chunk ref '{cref}'")),
    };
    if prefix.is_empty() {
        Ok(inner)
    } else {
        Ok(format!("{prefix}/{inner}"))
    }
}

pub fn manifest_chunk_ref(snap: &CloudSnapshotManifest, idx: usize) -> &str {
    snap.chunk_refs
        .get(idx)
        .map(String::as_str)
        .unwrap_or(&snap.chunks[idx])
}

pub fn validate_manifest(snap: &CloudSnapshotManifest) -> Result<(), String> {
    if snap.manifest_version != 1 && snap.manifest_version != 2 {
        return Err(format!(
            "unsupported cloud snapshot manifest version {}",
            snap.manifest_version
        ));
    }
    if snap.chunks.len() != snap.total_chunks {
        return Err(format!(
            "snapshot manifest chunk count mismatch: declared {} but lists {} chunks",
            snap.total_chunks,
            snap.chunks.len()
        ));
    }
    if snap.total_raw_bytes > 0 && snap.total_chunks == 0 {
        return Err(format!(
            "snapshot manifest declares {} raw bytes with 0 chunks",
            snap.total_raw_bytes
        ));
    }
    for h in &snap.chunks {
        if !is_valid_chunk_hash(h) {
            return Err(format!("invalid chunk hash '{h}' in manifest"));
        }
    }
    if snap.manifest_version >= 2 {
        if snap.chunk_refs.len() != snap.chunks.len() {
            return Err(format!(
                "snapshot manifest v{} missing chunk_refs ({} vs {})",
                snap.manifest_version,
                snap.chunk_refs.len(),
                snap.chunks.len()
            ));
        }
        if !snap.total_sha256.as_deref().is_some_and(is_valid_chunk_hash) {
            return Err("snapshot manifest missing valid total_sha256".to_owned());
        }
        if snap.encrypted {
            if !snap.key_id.as_deref().is_some_and(is_valid_key_id) {
                return Err("encrypted snapshot manifest missing valid key_id".to_owned());
            }
        } else if snap.key_id.is_some() {
            return Err("plaintext snapshot manifest unexpectedly specifies key_id".to_owned());
        }
        for (h, cref) in snap.chunks.iter().zip(snap.chunk_refs.iter()) {
            match parse_chunk_ref(cref) {
                Some(ChunkRefPolicy::Plain(ch)) if !snap.encrypted && ch == h => {}
                Some(ChunkRefPolicy::Encrypted { key_id, hash })
                    if snap.encrypted
                        && hash == h
                        && snap.key_id.as_deref() == Some(key_id) => {}
                _ => {
                    return Err(format!(
                        "snapshot manifest chunk_ref '{cref}' violates encryption/hash policy for chunk {h}"
                    ));
                }
            }
        }
    } else if !snap.chunk_refs.is_empty() {
        if snap.chunk_refs.len() != snap.chunks.len() {
            return Err("snapshot manifest chunk_refs length mismatch".to_owned());
        }
        for (h, cref) in snap.chunks.iter().zip(snap.chunk_refs.iter()) {
            if cref != h {
                return Err(format!("v1 manifest chunk_ref '{cref}' does not match '{h}'"));
            }
        }
    }
    Ok(())
}

pub fn check_snapshot_key(
    snap: &CloudSnapshotManifest,
    encryption_key: Option<&str>,
) -> Result<(), String> {
    if !snap.encrypted {
        return Ok(());
    }
    let key = encryption_key
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ENCRYPTION_KEY required to decrypt cloud backup chunk".to_owned())?;
    if let Some(expected_kid) = snap.key_id.as_deref() {
        let got_kid = compute_key_id(key);
        if got_kid != expected_kid {
            return Err(format!(
                "ENCRYPTION_KEY mismatch for snapshot {} (expected key_id {expected_kid}, got {got_kid})",
                snap.id
            ));
        }
    }
    Ok(())
}

pub fn decode_chunk_strict(
    blob: &[u8],
    expected_encrypted: bool,
    encryption_key: Option<&str>,
) -> Result<Vec<u8>, String> {
    if blob.is_empty() {
        return Err("empty chunk payload".to_owned());
    }
    match (expected_encrypted, blob[0]) {
        (true, MAGIC_PLAIN_GZ) => {
            return Err("expected encrypted chunk but got plaintext chunk".to_owned());
        }
        (false, MAGIC_ENC_GZ) => {
            return Err("expected plaintext chunk but got encrypted chunk".to_owned());
        }
        _ => {}
    }
    decode_chunk(blob, encryption_key)
}

fn derive_chunk_key(encryption_key: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"tm-cloud-chunk-v1:");
    h.update(encryption_key.as_bytes());
    h.finalize().into()
}

pub fn encode_chunk(raw: &[u8], encryption_key: Option<&str>) -> Result<Vec<u8>, String> {
    let mut gz = Vec::new();
    {
        let mut enc = GzEncoder::new(&mut gz, Compression::default());
        enc.write_all(raw).map_err(|e| format!("gzip error: {e}"))?;
        enc.finish().map_err(|e| format!("gzip finish error: {e}"))?;
    }
    if let Some(key_str) = encryption_key {
        let key = derive_chunk_key(key_str);
        let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
        let mut nonce_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let ct = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), gz.as_slice())
            .map_err(|e| format!("chunk encrypt error: {e}"))?;
        let mut out = Vec::with_capacity(1 + 12 + ct.len());
        out.push(MAGIC_ENC_GZ);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    } else {
        let mut out = Vec::with_capacity(1 + gz.len());
        out.push(MAGIC_PLAIN_GZ);
        out.extend_from_slice(&gz);
        Ok(out)
    }
}

pub fn decode_chunk(blob: &[u8], encryption_key: Option<&str>) -> Result<Vec<u8>, String> {
    if blob.is_empty() {
        return Err("empty chunk payload".to_owned());
    }
    let gz_bytes: Vec<u8> = match blob[0] {
        MAGIC_PLAIN_GZ => blob[1..].to_vec(),
        MAGIC_ENC_GZ => {
            if blob.len() < 13 {
                return Err("truncated encrypted chunk".to_owned());
            }
            let key_str = encryption_key
                .ok_or_else(|| "ENCRYPTION_KEY required to decrypt cloud backup chunk".to_owned())?;
            let key = derive_chunk_key(key_str);
            let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
            cipher
                .decrypt(Nonce::from_slice(&blob[1..13]), &blob[13..])
                .map_err(|_| "chunk decryption failed (wrong key or tampered data)".to_owned())?
        }
        other => return Err(format!("unknown chunk version byte 0x{other:02x}")),
    };
    let dec = GzDecoder::new(gz_bytes.as_slice());
    let mut raw = Vec::new();
    let max_bytes = (CDC_MAX * 2) as u64;
    dec.take(max_bytes + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("chunk gunzip failed: {e}"))?;
    if raw.len() as u64 > max_bytes {
        return Err("decompressed chunk exceeds maximum size limit".to_owned());
    }
    Ok(raw)
}

pub(super) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_encode(&digest)
}

