use crate::{
    db::models::NewUpload,
    error::*,
    routes::AppState,
    tokens,
    upload_session::{Registered, Session},
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use axum_extra::{
    headers::{authorization::Bearer, Authorization},
    TypedHeader,
};
use base64::Engine;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};

// ── POST /api/v1/uploads ─────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct CreateReq {
    pub header: String,             // base64-std of the SHME header bytes
    pub download_auth_hash: String, // hex SHA-256 of the client's download-auth token
    pub max_downloads: Option<i64>,
    pub expires_in_secs: Option<i64>,
    pub unlock_in_secs: Option<i64>, // if set, file is locked until now+unlock_in_secs
}

#[derive(Serialize)]
pub struct CreateResp {
    pub id: String,
    pub owner_token: String,
    pub upload_token: String,
}

pub async fn create(
    State(st): State<AppState>,
    Json(req): Json<CreateReq>,
) -> AppResult<Json<CreateResp>> {
    // Decode + validate header bytes
    let header = base64::engine::general_purpose::STANDARD
        .decode(req.header.as_bytes())
        .map_err(|_| AppError::BadRequest("header not base64".into()))?;
    if header.len() < 4 || &header[0..4] != b"SHME" {
        return Err(AppError::BadRequest("header missing SHME magic".into()));
    }

    // Validate max_downloads
    if let Some(md) = req.max_downloads {
        if md <= 0 {
            return Err(AppError::BadRequest("max_downloads must be > 0".into()));
        }
        if let Some(cap) = st.cfg.max_downloads_cap {
            if md > cap {
                return Err(AppError::BadRequest("max_downloads exceeds cap".into()));
            }
        }
    }

    let now = Utc::now();
    let ttl = req
        .expires_in_secs
        .unwrap_or(st.cfg.default_expiry_secs)
        .clamp(1, st.cfg.max_expiry_secs);
    let expires_at = Some(now + Duration::seconds(ttl));

    let unlock_at = match req.unlock_in_secs {
        None => None,
        Some(s) => {
            if s < 0 {
                return Err(AppError::BadRequest("unlock_in_secs must be >= 0".into()));
            }
            let d = Duration::try_seconds(s)
                .ok_or_else(|| AppError::BadRequest("unlock_in_secs out of range".into()))?;
            let unlock = now
                .checked_add_signed(d)
                .ok_or_else(|| AppError::BadRequest("unlock_in_secs out of range".into()))?;
            if let Some(exp) = expires_at {
                if unlock >= exp {
                    return Err(AppError::BadRequest(
                        "unlock_in_secs must be before expiry".into(),
                    ));
                }
            }
            Some(unlock)
        }
    };

    let id = tokens::new_id();
    let owner_token = tokens::gen_token();
    let upload_token = tokens::gen_token();
    let storage_key = format!("blobs/{id}");

    st.db
        .insert_upload(&NewUpload {
            id: id.clone(),
            owner_token_hash: tokens::sha256_hex(&owner_token),
            download_auth_hash: req.download_auth_hash,
            upload_token_hash: tokens::sha256_hex(&upload_token),
            upload_token_expires_at: now + Duration::seconds(st.cfg.upload_token_ttl_secs),
            header,
            storage_key,
            max_downloads: req.max_downloads,
            expires_at,
            unlock_at,
            created_at: now,
        })
        .await?;

    Ok(Json(CreateResp {
        id,
        owner_token,
        upload_token,
    }))
}

// ── PUT /api/v1/uploads/{id}/blob ────────────────────────────────────────────

/// Verify the bearer against the upload token without burning it. Chunked
/// uploads re-authenticate on every chunk and only commit on the last one.
async fn auth_upload(st: &AppState, id: &str, bearer: &str) -> AppResult<()> {
    let row = st.db.auth_row(id).await?.ok_or(AppError::NotFound)?;
    let (_owner, _dl, upload_hash, upload_exp) = row;

    // upload_token_hash being NULL means the blob was already uploaded (single-use cleared)
    let upload_hash = upload_hash.ok_or(AppError::Gone)?;

    // Check TTL
    if let Some(exp) = upload_exp {
        if exp <= Utc::now() {
            return Err(AppError::Gone);
        }
    }

    // Constant-time compare
    if !tokens::hash_eq(&upload_hash, &tokens::sha256_hex(bearer)) {
        return Err(AppError::Unauthorized);
    }
    Ok(())
}

pub async fn put_blob(
    Path(id): Path<String>,
    State(st): State<AppState>,
    // TypedHeader must come before body (body extractor must be last)
    TypedHeader(auth): TypedHeader<Authorization<Bearer>>,
    body: Body,
) -> AppResult<StatusCode> {
    auth_upload(&st, &id, auth.token()).await?;

    // Atomically consume the single-use upload token BEFORE streaming so two
    // concurrent PUTs cannot both pass the check and both write the same key.
    let storage_key = st.db.consume_upload_token(&id).await?.ok_or(AppError::Gone)?;
    let written = st
        .blob
        .put_stream(&storage_key, body)
        .await
        .map_err(AppError::Other)?;
    st.db.mark_blob_written(&id, written as i64).await?;

    Ok(StatusCode::NO_CONTENT)
}

// ── Resumable chunked upload ─────────────────────────────────────────────────
//
// PATCH /api/v1/uploads/{id}/blob  - append one chunk at `Upload-Offset`;
//   `Upload-Complete: ?1` on the last one commits the blob.
// HEAD  /api/v1/uploads/{id}/blob  - how many bytes the server already holds,
//   so an interrupted client knows where to resume.
//
// Header names follow the IETF resumable-uploads draft. A single PUT of the
// whole body (above) still works and stays the fast path for small drops; the
// chunked route exists because intermediaries cap request bodies - Cloudflare
// rejects anything over 100 MB, nginx over 1 MB by default.

pub const UPLOAD_OFFSET: &str = "upload-offset";
pub const UPLOAD_COMPLETE: &str = "upload-complete";

fn offset_response(status: StatusCode, offset: u64) -> Response {
    let mut res = status.into_response();
    res.headers_mut().insert(UPLOAD_OFFSET, HeaderValue::from(offset));
    res
}

fn parse_offset(headers: &HeaderMap) -> AppResult<u64> {
    headers
        .get(UPLOAD_OFFSET)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or_else(|| AppError::BadRequest("Upload-Offset must be a non-negative integer".into()))
}

fn parse_complete(headers: &HeaderMap) -> bool {
    headers
        .get(UPLOAD_COMPLETE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| matches!(v.trim(), "?1" | "1" | "true"))
}

pub async fn patch_blob(
    Path(id): Path<String>,
    State(st): State<AppState>,
    TypedHeader(auth): TypedHeader<Authorization<Bearer>>,
    headers: HeaderMap,
    // Body last. Buffered on purpose: a chunk is bounded by the route's body
    // limit, and writing it as a unit is what makes `offset` exact - a chunk is
    // either fully appended and counted, or not appended at all.
    chunk: Bytes,
) -> AppResult<Response> {
    let claimed_offset = parse_offset(&headers)?;
    let is_final = parse_complete(&headers);
    auth_upload(&st, &id, auth.token()).await?;

    let sess = match st.sessions.get(&id) {
        Some(s) => s,
        None => {
            // Nothing open for this id: only a chunk starting at zero can begin
            // one. Anything else is a client resuming onto a session we lost
            // (restart, idle sweep) - tell it to start over from 0.
            if claimed_offset != 0 {
                return Ok(offset_response(StatusCode::CONFLICT, 0));
            }
            let key = st.db.storage_key_pending(&id).await?.ok_or(AppError::Gone)?;
            let writer = st.blob.begin_multipart(&key).await.map_err(AppError::Other)?;
            match st.sessions.register(&id, Session::new(key, writer)) {
                Registered::Fresh(s) => s,
                Registered::Raced { winner, mut loser } => {
                    loser.abort().await;
                    winner
                }
                Registered::AtCapacity(mut s) => {
                    s.abort().await;
                    return Err(AppError::Busy);
                }
            }
        }
    };

    let mut g = sess.lock().await;

    // Out of sync - most often a retry of a chunk whose 204 never reached the
    // client. Report the true offset so it re-slices instead of restarting.
    if claimed_offset != g.offset {
        return Ok(offset_response(StatusCode::CONFLICT, g.offset));
    }

    if st.cfg.max_file_size > 0 && g.offset + chunk.len() as u64 > st.cfg.max_file_size {
        g.abort().await;
        drop(g);
        st.sessions.remove(&id);
        return Err(AppError::TooLarge);
    }

    if let Err(e) = g.write_chunk(&chunk).await {
        g.abort().await;
        drop(g);
        st.sessions.remove(&id);
        return Err(AppError::Other(e));
    }

    if !is_final {
        return Ok(offset_response(StatusCode::NO_CONTENT, g.offset));
    }

    // Commit. Burn the single-use token first: if a concurrent whole-file PUT
    // already claimed this id, we must not also write the object.
    if st.db.consume_upload_token(&id).await?.is_none() {
        g.abort().await;
        drop(g);
        st.sessions.remove(&id);
        return Err(AppError::Gone);
    }

    let finished = g.finish().await;
    drop(g);
    st.sessions.remove(&id);
    let total = finished.map_err(AppError::Other)?;
    st.db.mark_blob_written(&id, total as i64).await?;

    Ok(offset_response(StatusCode::NO_CONTENT, total))
}

pub async fn head_blob(
    Path(id): Path<String>,
    State(st): State<AppState>,
    TypedHeader(auth): TypedHeader<Authorization<Bearer>>,
) -> AppResult<Response> {
    auth_upload(&st, &id, auth.token()).await?;
    let offset = match st.sessions.get(&id) {
        Some(s) => s.lock().await.offset,
        None => 0,
    };
    Ok(offset_response(StatusCode::NO_CONTENT, offset))
}

// ── GET /api/v1/uploads/{id}/status ─────────────────────────────────────────

#[derive(Serialize)]
pub struct StatusResp {
    pub download_count: i64,
    pub max_downloads: Option<i64>,
    pub expires_at: Option<String>,
    pub unlock_at: Option<String>,
    pub size_cipher: i64,
    pub created_at: String,
}

pub async fn status(
    Path(id): Path<String>,
    State(st): State<AppState>,
    TypedHeader(auth): TypedHeader<Authorization<Bearer>>,
) -> AppResult<Json<StatusResp>> {
    let owner_hash = tokens::sha256_hex(auth.token());
    let row = st.db.status(&id, &owner_hash).await?.ok_or(AppError::NotFound)?;
    Ok(Json(StatusResp {
        download_count: row.download_count,
        max_downloads: row.max_downloads,
        expires_at: row.expires_at.map(|t| t.to_rfc3339()),
        unlock_at: row.unlock_at.map(|t| t.to_rfc3339()),
        size_cipher: row.size_cipher,
        created_at: row.created_at.to_rfc3339(),
    }))
}

// ── DELETE /api/v1/uploads/{id} ───────────────────────────────────────────────

pub async fn delete(
    Path(id): Path<String>,
    State(st): State<AppState>,
    TypedHeader(auth): TypedHeader<Authorization<Bearer>>,
) -> AppResult<StatusCode> {
    let owner_hash = tokens::sha256_hex(auth.token());
    match st.db.delete_by_owner(&id, &owner_hash).await? {
        Some(storage_key) => {
            let _ = st.blob.delete(&storage_key).await; // best-effort
            Ok(StatusCode::NO_CONTENT)
        }
        None => Err(AppError::NotFound),
    }
}
