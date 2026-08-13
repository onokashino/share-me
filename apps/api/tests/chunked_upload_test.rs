//! Resumable chunked upload: PATCH .../blob with Upload-Offset, HEAD for the
//! resume point. Covers the case a single PUT cannot serve - a payload larger
//! than what an intermediary will accept in one request body.

use futures_util::TryStreamExt;
mod common;

const CHUNK: usize = 8 * 1024;

async fn spawn() -> (String, share_me_api::db::Db, share_me_api::storage::BlobStore) {
    let (router, db, blob, db_dir, blob_dir) = common::build_state_with_handles().await;
    // Keep the temp dirs alive for the whole test process.
    Box::leak(Box::new(db_dir));
    Box::leak(Box::new(blob_dir));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .expect("server error");
    });
    (base, db, blob)
}

async fn create_upload(base: &str, client: &reqwest::Client) -> (String, String) {
    let body = serde_json::json!({
        "header": common::header_b64(),
        "download_auth_hash": common::dl_hash("tok"),
    });
    let resp = client
        .post(format!("{base}/api/v1/uploads"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "create failed");
    let v: serde_json::Value = resp.json().await.unwrap();
    (
        v["id"].as_str().unwrap().to_string(),
        v["upload_token"].as_str().unwrap().to_string(),
    )
}

async fn patch_chunk(
    base: &str,
    client: &reqwest::Client,
    id: &str,
    token: &str,
    offset: u64,
    chunk: &[u8],
    last: bool,
) -> reqwest::Response {
    client
        .patch(format!("{base}/api/v1/uploads/{id}/blob"))
        .bearer_auth(token)
        .header("upload-offset", offset.to_string())
        .header("upload-complete", if last { "?1" } else { "?0" })
        .body(chunk.to_vec())
        .send()
        .await
        .unwrap()
}

fn offset_of(res: &reqwest::Response) -> u64 {
    res.headers()
        .get("upload-offset")
        .expect("Upload-Offset header must be present")
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}

async fn stored_bytes(blob: &share_me_api::storage::BlobStore, id: &str) -> Vec<u8> {
    let mut stream = blob
        .get_stream(&format!("blobs/{id}"))
        .await
        .expect("blob must exist in store");
    let mut got = Vec::new();
    while let Some(chunk) = stream.try_next().await.unwrap() {
        got.extend_from_slice(&chunk);
    }
    got
}

/// The whole point: a payload delivered as several bounded requests lands as one
/// byte-identical blob.
#[tokio::test]
async fn chunked_upload_reassembles_exactly() {
    let (base, db, blob) = spawn().await;
    let client = reqwest::Client::new();
    let (id, token) = create_upload(&base, &client).await;

    // Deliberately not a multiple of CHUNK, so the last chunk is a short one.
    let payload: Vec<u8> = (0..CHUNK * 3 + 1234).map(|i| (i % 251) as u8).collect();

    let mut offset = 0u64;
    while (offset as usize) < payload.len() {
        let end = usize::min(offset as usize + CHUNK, payload.len());
        let last = end == payload.len();
        let res = patch_chunk(
            &base,
            &client,
            &id,
            &token,
            offset,
            &payload[offset as usize..end],
            last,
        )
        .await;
        assert_eq!(res.status(), 204, "chunk at {offset} rejected");
        offset = offset_of(&res);
        assert_eq!(offset as usize, end, "server offset must track what it accepted");
    }

    assert_eq!(stored_bytes(&blob, &id).await, payload);

    // Committed exactly like the single-PUT path: token burnt, size recorded.
    let (_owner, _dl, upload_hash, _exp) = db.auth_row(&id).await.unwrap().unwrap();
    assert!(upload_hash.is_none(), "token must be burnt after the final chunk");
    assert!(
        db.get_header(&id, chrono::Utc::now()).await.unwrap().is_some(),
        "blob must be marked written"
    );
}

/// HEAD tells an interrupted client where to pick up.
#[tokio::test]
async fn head_reports_resume_offset() {
    let (base, _db, _blob) = spawn().await;
    let client = reqwest::Client::new();
    let (id, token) = create_upload(&base, &client).await;

    let head = client
        .head(format!("{base}/api/v1/uploads/{id}/blob"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 204);
    assert_eq!(offset_of(&head), 0, "nothing uploaded yet");

    let res = patch_chunk(&base, &client, &id, &token, 0, &[7u8; CHUNK], false).await;
    assert_eq!(res.status(), 204);

    let head = client
        .head(format!("{base}/api/v1/uploads/{id}/blob"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(offset_of(&head), CHUNK as u64, "must report bytes already held");
}

/// A chunk whose 204 never reached the client gets resent. The server must not
/// append it twice - it reports the true offset so the client re-slices.
#[tokio::test]
async fn replayed_chunk_is_refused_with_true_offset() {
    let (base, _db, blob) = spawn().await;
    let client = reqwest::Client::new();
    let (id, token) = create_upload(&base, &client).await;

    let first = vec![1u8; CHUNK];
    let res = patch_chunk(&base, &client, &id, &token, 0, &first, false).await;
    assert_eq!(res.status(), 204);

    // Same chunk, same offset, second time.
    let replay = patch_chunk(&base, &client, &id, &token, 0, &first, false).await;
    assert_eq!(replay.status(), 409, "replay must not append");
    assert_eq!(offset_of(&replay), CHUNK as u64, "409 must carry the real offset");

    // Client re-slices from the reported offset and finishes normally.
    let second = vec![2u8; 16];
    let res = patch_chunk(&base, &client, &id, &token, CHUNK as u64, &second, true).await;
    assert_eq!(res.status(), 204);

    let mut expected = first.clone();
    expected.extend_from_slice(&second);
    assert_eq!(stored_bytes(&blob, &id).await, expected);
}

/// A chunk landing at the wrong place is refused rather than silently
/// corrupting the blob with a gap.
#[tokio::test]
async fn offset_gap_is_refused() {
    let (base, _db, _blob) = spawn().await;
    let client = reqwest::Client::new();
    let (id, token) = create_upload(&base, &client).await;

    let res = patch_chunk(&base, &client, &id, &token, 0, &[1u8; CHUNK], false).await;
    assert_eq!(res.status(), 204);

    // Skip ahead past what the server holds.
    let res = patch_chunk(&base, &client, &id, &token, (CHUNK * 5) as u64, &[3u8; 64], false).await;
    assert_eq!(res.status(), 409);
    assert_eq!(offset_of(&res), CHUNK as u64);
}

/// Resuming onto a session the server no longer has (restart, idle sweep) is
/// answered with offset 0, not a burnt upload.
#[tokio::test]
async fn resume_without_session_restarts_at_zero() {
    let (base, _db, _blob) = spawn().await;
    let client = reqwest::Client::new();
    let (id, token) = create_upload(&base, &client).await;

    let res = patch_chunk(&base, &client, &id, &token, 4096, &[9u8; 64], false).await;
    assert_eq!(res.status(), 409);
    assert_eq!(offset_of(&res), 0, "no session → start over from the beginning");
}

/// The single-use token still gates chunked uploads, and it stays usable across
/// chunks - the old failure mode was burning it before the bytes landed.
#[tokio::test]
async fn token_is_checked_every_chunk_and_burnt_only_at_the_end() {
    let (base, db, _blob) = spawn().await;
    let client = reqwest::Client::new();
    let (id, token) = create_upload(&base, &client).await;

    let bad = patch_chunk(&base, &client, &id, "not-the-token", 0, &[1u8; 64], false).await;
    assert_eq!(bad.status(), 401);

    let res = patch_chunk(&base, &client, &id, &token, 0, &[1u8; CHUNK], false).await;
    assert_eq!(res.status(), 204);

    // Mid-upload the token must still be live, or a resume could never
    // authenticate.
    let (_owner, _dl, upload_hash, _exp) = db.auth_row(&id).await.unwrap().unwrap();
    assert!(upload_hash.is_some(), "token must survive until the upload commits");

    let res = patch_chunk(&base, &client, &id, &token, CHUNK as u64, &[2u8; 8], true).await;
    assert_eq!(res.status(), 204);

    let (_owner, _dl, upload_hash, _exp) = db.auth_row(&id).await.unwrap().unwrap();
    assert!(upload_hash.is_none(), "token must be burnt once committed");

    // And a further chunk against the committed upload is gone, not accepted.
    let after = patch_chunk(&base, &client, &id, &token, 0, &[3u8; 8], false).await;
    assert_eq!(after.status(), 410);
}

/// Upload-Offset is mandatory: without it the server cannot place the bytes.
#[tokio::test]
async fn missing_offset_header_is_a_bad_request() {
    let (base, _db, _blob) = spawn().await;
    let client = reqwest::Client::new();
    let (id, token) = create_upload(&base, &client).await;

    let res = client
        .patch(format!("{base}/api/v1/uploads/{id}/blob"))
        .bearer_auth(&token)
        .body(vec![0u8; 32])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
}
