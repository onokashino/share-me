//! In-memory sessions for resumable chunked uploads.
//!
//! A chunked upload (`PATCH /api/v1/uploads/{id}/blob`) keeps one open multipart
//! writer per upload id between requests, so each chunk appends without the
//! client resending what came before. That is what lets a transfer survive a
//! proxy that caps request bodies (Cloudflare stops at 100 MB) and a dropped
//! connection mid-file.
//!
//! Sessions live only in this process: a restart drops them and the client
//! starts over. That is deliberate. Persisting S3 part lists would buy
//! multi-replica resume that the single-container deployment never uses, at the
//! cost of a schema and a reconciliation path. The trade is documented rather
//! than hidden: `SessionStore` is the single owner of that decision.

use object_store::WriteMultipart;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;
use tokio::sync::Mutex;

/// Ceiling on concurrently open sessions. Each one pins an open multipart
/// writer and its buffered parts, so an unbounded map is a memory-exhaustion
/// lever for an unauthenticated-ish caller (anyone holding a fresh upload id).
pub const MAX_LIVE_SESSIONS: usize = 64;

pub struct Session {
    /// Bytes durably handed to the writer so far - the resume point.
    pub offset: u64,
    pub storage_key: String,
    pub touched: Instant,
    writer: Option<WriteMultipart>,
}

impl Session {
    pub fn new(storage_key: String, writer: WriteMultipart) -> Self {
        Self {
            offset: 0,
            storage_key,
            touched: Instant::now(),
            writer: Some(writer),
        }
    }

    /// Append one fully-buffered chunk. The caller must hold the session lock,
    /// which is what makes `offset` an accurate resume point: a chunk is either
    /// written whole and counted, or the request failed before it got here.
    pub async fn write_chunk(&mut self, chunk: &[u8]) -> anyhow::Result<()> {
        let w = self
            .writer
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("upload session already finished"))?;
        w.wait_for_capacity(8).await?;
        w.write(chunk);
        self.offset += chunk.len() as u64;
        self.touched = Instant::now();
        Ok(())
    }

    /// Flush and close the multipart. Returns total bytes written.
    pub async fn finish(&mut self) -> anyhow::Result<u64> {
        let w = self
            .writer
            .take()
            .ok_or_else(|| anyhow::anyhow!("upload session already finished"))?;
        w.finish().await?;
        Ok(self.offset)
    }

    /// Best-effort discard, so S3 does not keep orphaned multipart parts.
    pub async fn abort(&mut self) {
        if let Some(w) = self.writer.take() {
            let _ = w.abort().await;
        }
    }
}

/// Outcome of racing two first-chunk requests for the same upload id.
pub enum Registered {
    /// This caller's session was installed.
    Fresh(Arc<Mutex<Session>>),
    /// Someone else installed one first; `loser` still needs aborting.
    Raced {
        winner: Arc<Mutex<Session>>,
        loser: Session,
    },
    /// Too many sessions already open.
    AtCapacity(Session),
}

#[derive(Clone, Default)]
pub struct SessionStore {
    inner: Arc<StdMutex<HashMap<String, Arc<Mutex<Session>>>>>,
}

impl SessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, id: &str) -> Option<Arc<Mutex<Session>>> {
        self.inner.lock().unwrap().get(id).cloned()
    }

    /// Install `session` for `id`. Creating the writer is async and therefore
    /// happens outside the map lock, so two first chunks can both arrive with a
    /// writer in hand; exactly one wins and the other is handed back to abort.
    pub fn register(&self, id: &str, session: Session) -> Registered {
        let mut map = self.inner.lock().unwrap();
        if let Some(existing) = map.get(id) {
            return Registered::Raced {
                winner: existing.clone(),
                loser: session,
            };
        }
        if map.len() >= MAX_LIVE_SESSIONS {
            return Registered::AtCapacity(session);
        }
        let arc = Arc::new(Mutex::new(session));
        map.insert(id.to_string(), arc.clone());
        Registered::Fresh(arc)
    }

    pub fn remove(&self, id: &str) -> Option<Arc<Mutex<Session>>> {
        self.inner.lock().unwrap().remove(id)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Detach sessions idle for longer than `idle`. Returned sessions still own
    /// a live writer; the caller aborts them (an async step, so it cannot happen
    /// under the map lock).
    pub fn take_stale(&self, idle: std::time::Duration) -> Vec<(String, Arc<Mutex<Session>>)> {
        let now = Instant::now();
        let mut map = self.inner.lock().unwrap();
        let stale: Vec<String> = map
            .iter()
            .filter_map(|(id, s)| match s.try_lock() {
                // A locked session has a chunk in flight - never reap that.
                Ok(g) if now.duration_since(g.touched) > idle => Some(id.clone()),
                _ => None,
            })
            .collect();
        stale
            .into_iter()
            .filter_map(|id| map.remove(&id).map(|s| (id, s)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_is_single_winner() {
        let store = SessionStore::new();
        // Sessions without a writer are enough to exercise the map bookkeeping;
        // write_chunk/finish are covered by the HTTP-level tests.
        let mk = || Session {
            offset: 0,
            storage_key: "blobs/x".into(),
            touched: Instant::now(),
            writer: None,
        };

        assert!(matches!(store.register("a", mk()), Registered::Fresh(_)));
        assert!(matches!(store.register("a", mk()), Registered::Raced { .. }));
        assert_eq!(store.len(), 1);

        assert!(store.remove("a").is_some());
        assert!(store.is_empty());
    }

    #[test]
    fn register_refuses_past_capacity() {
        let store = SessionStore::new();
        let mk = || Session {
            offset: 0,
            storage_key: "blobs/x".into(),
            touched: Instant::now(),
            writer: None,
        };
        for i in 0..MAX_LIVE_SESSIONS {
            assert!(matches!(store.register(&format!("id{i}"), mk()), Registered::Fresh(_)));
        }
        assert!(matches!(store.register("one-too-many", mk()), Registered::AtCapacity(_)));
        assert_eq!(store.len(), MAX_LIVE_SESSIONS);
    }

    #[test]
    fn take_stale_only_reaps_idle_sessions() {
        let store = SessionStore::new();
        let old = Session {
            offset: 0,
            storage_key: "blobs/old".into(),
            touched: Instant::now() - std::time::Duration::from_secs(600),
            writer: None,
        };
        let fresh = Session {
            offset: 0,
            storage_key: "blobs/fresh".into(),
            touched: Instant::now(),
            writer: None,
        };
        store.register("old", old);
        store.register("fresh", fresh);

        let reaped = store.take_stale(std::time::Duration::from_secs(300));
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].0, "old");
        assert_eq!(store.len(), 1);
        assert!(store.get("fresh").is_some());
    }
}
