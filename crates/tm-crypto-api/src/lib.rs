pub mod error;
pub mod oauth;
pub mod owner_api;
pub mod streaming;
pub mod vault;

pub use error::{ApiError, Result};
pub use owner_api::{ApiVehicle, OwnerApiClient, TelemetrySource};
pub use streaming::{
    StreamBlindKind, StreamEvent, StreamFrame, StreamSessionEnd, is_valid_frame, parse_stream_csv,
};
pub use vault::Vault;

/// Streams an HTTP response body up to `max_bytes`, rejecting oversized payloads
/// before an unbounded heap buffer can be allocated on a constrained runtime.
pub async fn read_response_bytes_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let status = resp.status().as_u16();
    if let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        return Err(ApiError::Unexpected {
            status,
            body: format!("response content-length {cl} exceeded {max_bytes}-byte cap"),
        });
    }
    let init_cap = resp
        .content_length()
        .map(|l| (l as usize).min(max_bytes))
        .unwrap_or_else(|| max_bytes.min(4096));
    let mut buf = Vec::with_capacity(init_cap);
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ApiError::Unexpected {
                status,
                body: format!("response exceeded {max_bytes}-byte cap"),
            });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}
