/**
 * blob-upload.ts — Client-only; direct browser→Rust blob upload.
 *
 * The ciphertext goes up as a series of bounded PATCHes (the resumable protocol
 * lives in apps/api/src/routes/uploads.rs). Each request carries a plain byte
 * body, so this needs nothing beyond ordinary fetch (no request streaming, no
 * browser gate) and only one chunk is ever resident.
 *
 * Why not one PUT: a single request body is bounded by whatever sits in front of
 * the API. Cloudflare rejects bodies over 100 MB, nginx over 1 MB by default,
 * and a drop at any point costs the whole transfer.
 *
 * The upload token is single-use, but the server only burns it when the final
 * chunk commits, so an interrupted transfer can still be resumed.
 */

/** Bytes per PATCH. Comfortably under every proxy cap we know of, and small
 *  enough that a dropped connection costs little to redo. */
export const UPLOAD_CHUNK_BYTES = 8 * 1024 * 1024;

const MAX_CHUNK_ATTEMPTS = 5;

/** Statuses worth another go: the server is shedding load, not refusing the
 *  request. 429 is the one to expect, because splitting a transfer into chunks
 *  multiplies how many requests it costs against a per-second limit. */
const RETRYABLE_STATUS = new Set([429, 500, 502, 503, 504]);

/** `Retry-After` in seconds or as an HTTP date, in ms. Undefined if absent or
 *  unparseable, in which case the caller falls back to its own backoff. */
function retryAfterMs(header: string | null): number | undefined {
  if (!header) return undefined;
  const secs = Number(header);
  if (Number.isFinite(secs)) return Math.max(0, secs * 1000);
  const at = Date.parse(header);
  return Number.isNaN(at) ? undefined : Math.max(0, at - Date.now());
}

/** Pull exactly `n` bytes off the front of a queue of buffers. */
function takeBytes(queue: Uint8Array[], n: number): Uint8Array {
  const out = new Uint8Array(n);
  let filled = 0;
  while (filled < n) {
    const head = queue[0];
    const need = n - filled;
    if (head.length <= need) {
      out.set(head, filled);
      filled += head.length;
      queue.shift();
    } else {
      out.set(head.subarray(0, need), filled);
      queue[0] = head.subarray(need);
      filled = n;
    }
  }
  return out;
}

function delay(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const t = setTimeout(resolve, ms);
    signal?.addEventListener(
      'abort',
      () => {
        clearTimeout(t);
        reject(new DOMException('Upload aborted', 'AbortError'));
      },
      { once: true },
    );
  });
}

/**
 * Upload `source` as a series of bounded PATCHes. `totalLength` is only used to
 * report progress; the server, not the client, is authoritative about how many
 * bytes have landed.
 */
export async function putBlobChunked(
  id: string,
  uploadToken: string,
  source: ReadableStream<Uint8Array>,
  totalLength: number,
  onProgress: (p: number) => void,
  signal?: AbortSignal,
  chunkBytes: number = UPLOAD_CHUNK_BYTES,
): Promise<void> {
  const url = `/api/v1/uploads/${id}/blob`;

  const sendChunk = async (offset: number, body: Uint8Array, isFinal: boolean): Promise<void> => {
    let lastError: unknown;
    let waitMs = 0;
    for (let attempt = 0; attempt < MAX_CHUNK_ATTEMPTS; attempt++) {
      if (waitMs > 0) await delay(waitMs, signal);
      waitMs = 500 * 2 ** attempt; // backoff for the next round, unless overridden
      try {
        const res = await fetch(url, {
          method: 'PATCH',
          headers: {
            Authorization: `Bearer ${uploadToken}`,
            'Content-Type': 'application/octet-stream',
            'Upload-Offset': String(offset),
            'Upload-Complete': isFinal ? '?1' : '?0',
          },
          body: body as unknown as BodyInit,
          signal,
        });
        if (res.status === 204) return;
        if (res.status === 409) {
          // The server disagrees about where we are. The benign cause is a
          // retry of a chunk whose 204 was lost in transit: it already holds
          // these bytes, so treat that as done. Anything else means the stream
          // and the server have diverged, and we cannot rewind a stream.
          const at = Number(res.headers.get('Upload-Offset'));
          if (at === offset + body.length) return;
          throw new Error(`upload out of sync: server holds ${at} bytes, expected ${offset}`);
        }
        if (RETRYABLE_STATUS.has(res.status)) {
          // Retry-After is a floor, not a replacement for the backoff.
          // tower_governor reports any sub-second wait as `0`, and obeying that
          // literally spends the whole attempt budget in a few milliseconds
          // without ever letting quota accrue.
          const after = retryAfterMs(res.headers.get('Retry-After'));
          if (after !== undefined) waitMs = Math.max(waitMs, after);
          lastError = new Error(`upload failed: HTTP ${res.status}`);
          continue;
        }
        throw new Error(`upload failed: HTTP ${res.status}`);
      } catch (e) {
        if (signal?.aborted) throw e;
        // fetch rejects with TypeError on network faults, the only class of
        // failure a retry can fix. Any other HTTP status will not change.
        if (!(e instanceof TypeError)) throw e;
        lastError = e;
      }
    }
    throw lastError instanceof Error ? lastError : new Error('network error during upload');
  };

  const reader = source.getReader();
  const pending: Uint8Array[] = [];
  let pendingLen = 0;
  let offset = 0;
  let drained = false;
  let sentFinal = false;

  try {
    while (!drained) {
      const r = await reader.read();
      if (r.done) {
        drained = true;
      } else {
        pending.push(r.value);
        pendingLen += r.value.length;
      }

      while (pendingLen >= chunkBytes || (drained && pendingLen > 0)) {
        const take = Math.min(chunkBytes, pendingLen);
        const body = takeBytes(pending, take);
        pendingLen -= take;
        const isFinal = drained && pendingLen === 0;
        await sendChunk(offset, body, isFinal);
        offset += take;
        sentFinal ||= isFinal;
        if (totalLength > 0) onProgress(Math.min(1, offset / totalLength));
      }
    }

    // An empty payload, or one that ended exactly on a chunk boundary, still
    // needs a request carrying the completion flag.
    if (!sentFinal) {
      await sendChunk(offset, new Uint8Array(0), true);
    }
    onProgress(1);
  } finally {
    reader.releaseLock();
  }
}
