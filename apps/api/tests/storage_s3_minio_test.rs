// MinIO S3 integration tests.
// Require a running Docker daemon.  Skipped by default via #[ignore].
// Run explicitly with:  cargo test storage_s3_minio -- --ignored

use axum::body::Body;
use aws_config::BehaviorVersion;
use aws_sdk_s3::config::Credentials;
use futures_util::TryStreamExt;
use share_me_api::{config::Config, storage::BlobStore, upload_session::Session};
use testcontainers_modules::{
    minio::MinIO,
    testcontainers::{runners::AsyncRunner, ContainerAsync},
};

/// Start MinIO, create the bucket, and point a BlobStore at it. The returned
/// container must stay alive for as long as the store is used.
async fn minio_store() -> (BlobStore, ContainerAsync<MinIO>) {
    let node = MinIO::default().start().await.expect("start MinIO container");
    let port = node.get_host_port_ipv4(9000).await.expect("get MinIO port");
    let endpoint = format!("http://127.0.0.1:{port}");

    // object_store does NOT create buckets, so make it with the AWS SDK first.
    let creds = Credentials::new("minioadmin", "minioadmin", None, None, "minio");
    let sdk_cfg = aws_config::defaults(BehaviorVersion::latest())
        .region("us-east-1")
        .credentials_provider(creds)
        .endpoint_url(&endpoint)
        .load()
        .await;
    let s3_client = aws_sdk_s3::Client::new(&sdk_cfg);

    // MinIO path-style: force_path_style must be set on the sdk config or
    // via the custom endpoint.  The aws-sdk-s3 v1 client auto-uses path-style
    // when a custom endpoint is provided.
    let bucket = "test-bucket";
    s3_client
        .create_bucket()
        .bucket(bucket)
        .send()
        .await
        .expect("create bucket");

    let mut cfg = Config::default();
    cfg.public_base_url = "http://localhost".into();
    cfg.storage_backend = "s3".into();
    cfg.s3_bucket = bucket.into();
    cfg.s3_access_key = "minioadmin".into();
    cfg.s3_secret_key = "minioadmin".into();
    cfg.s3_region = Some("us-east-1".into());
    cfg.s3_endpoint = Some(endpoint);

    let store = BlobStore::from_config(&cfg).expect("build BlobStore");
    (store, node)
}

async fn read_back(store: &BlobStore, key: &str) -> Vec<u8> {
    let mut stream = store.get_stream(key).await.expect("get_stream");
    let mut got: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.try_next().await.expect("stream read") {
        got.extend_from_slice(&chunk);
    }
    got
}

#[tokio::test]
#[ignore = "requires docker (MinIO)"]
async fn storage_s3_minio_roundtrip() {
    let (store, _node) = minio_store().await;

    // ── Round-trip: put_stream → get_stream → delete ──────────────────────────
    let payload = b"hello minio from share-me".to_vec();
    let key = "test/hello.bin";

    let written = store
        .put_stream(key, Body::from(payload.clone()))
        .await
        .expect("put_stream");
    assert_eq!(written, payload.len() as u64, "written bytes must match payload length");

    assert_eq!(read_back(&store, key).await, payload, "retrieved bytes must match uploaded payload");

    store.delete(key).await.expect("delete");

    // confirm deletion: get_stream should now error
    let get_result = store.get_stream(key).await;
    assert!(
        get_result.is_err(),
        "get_stream after delete must return an error"
    );
}

/// The chunked upload path keeps one multipart writer open across several
/// requests. S3 rejects any non-final part under 5 MB, and the PATCH handler
/// can hand the writer a short tail and an empty completion chunk, a pattern
/// the local filesystem backend accepts silently. Exercise it against real S3.
#[tokio::test]
#[ignore = "requires docker (MinIO)"]
async fn chunked_session_roundtrip_on_s3() {
    let (store, _node) = minio_store().await;
    let key = "test/chunked.bin";

    let writer = store.begin_multipart(key).await.expect("begin_multipart");
    let mut session = Session::new(key.to_string(), writer);

    // Same shape the handler produces: full chunks, a short tail, then the empty
    // completion chunk that a boundary-aligned payload triggers.
    let chunk = vec![0xA5u8; 8 * 1024 * 1024];
    let tail = vec![0x5Au8; 1234];
    session.write_chunk(&chunk).await.expect("chunk 1");
    session.write_chunk(&chunk).await.expect("chunk 2");
    session.write_chunk(&tail).await.expect("short tail");
    session.write_chunk(&[]).await.expect("empty completion chunk");

    let total = session.finish().await.expect("finish multipart");
    let expected: Vec<u8> = chunk.iter().chain(chunk.iter()).chain(tail.iter()).copied().collect();
    assert_eq!(total as usize, expected.len(), "offset must count every byte written");

    assert_eq!(read_back(&store, key).await, expected, "S3 must reassemble the parts byte for byte");
}

/// An abandoned session must not leave the object half-written, so a client that
/// gives up cannot publish a truncated blob.
#[tokio::test]
#[ignore = "requires docker (MinIO)"]
async fn aborted_session_leaves_no_object_on_s3() {
    let (store, _node) = minio_store().await;
    let key = "test/aborted.bin";

    let writer = store.begin_multipart(key).await.expect("begin_multipart");
    let mut session = Session::new(key.to_string(), writer);
    session
        .write_chunk(&vec![0x11u8; 6 * 1024 * 1024])
        .await
        .expect("chunk 1");
    session.abort().await;

    assert!(
        store.get_stream(key).await.is_err(),
        "an aborted multipart must not leave a readable object behind"
    );
}
