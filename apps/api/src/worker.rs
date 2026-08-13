use crate::{db::Db, storage::BlobStore, upload_session::SessionStore};
use chrono::{Duration, Utc};
use std::time::Duration as StdDuration;
use tokio::time::{interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

/// How long a resumable upload may sit untouched before its session (and the
/// multipart parts behind it) are discarded.
pub const SESSION_IDLE_SECS: u64 = 30 * 60;

/// Drop resumable-upload sessions that went quiet, aborting their multipart
/// writers so S3 keeps no orphaned parts. Returns how many were reaped.
pub async fn sweep_sessions(sessions: &SessionStore, idle: StdDuration) -> usize {
    let stale = sessions.take_stale(idle);
    for (id, sess) in &stale {
        sess.lock().await.abort().await;
        tracing::info!(%id, "resumable upload session expired");
    }
    stale.len()
}

pub async fn sweep_once(db: &Db, blob: &BlobStore, resume_ttl_secs: i64) -> anyhow::Result<usize> {
    let now = Utc::now();
    let resume_cutoff = now - Duration::seconds(resume_ttl_secs);
    let doomed = db.query_doomed(now, resume_cutoff).await?;
    let mut removed = 0;
    for (id, storage_key) in &doomed {
        if let Err(e) = blob.delete(storage_key).await {
            tracing::warn!(%id, error = %e, "blob delete failed; will retry next sweep");
            continue;
        }
        db.delete_row(id).await?;
        removed += 1;
    }
    Ok(removed)
}

pub async fn expiry_worker(
    db: Db,
    blob: BlobStore,
    sessions: SessionStore,
    resume_ttl_secs: i64,
    period: StdDuration,
    token: CancellationToken,
) {
    let idle = StdDuration::from_secs(SESSION_IDLE_SECS);
    let mut ticker = interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = token.cancelled() => {
                tracing::info!("expiry worker shutting down");
                break;
            }
            _ = ticker.tick() => {
                if let Err(e) = sweep_once(&db, &blob, resume_ttl_secs).await {
                    tracing::error!(error = %e, "expiry sweep failed");
                }
                sweep_sessions(&sessions, idle).await;
            }
        }
    }
}
