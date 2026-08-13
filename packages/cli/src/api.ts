import { t } from './i18n';

export interface CreateResp {
  id: string;
  owner_token: string;
  upload_token: string;
}

export interface CreateBody {
  header: string;
  download_auth_hash: string;
  max_downloads: number | null;
  expires_in_secs: number | null;
  unlock_in_secs: number | null;
}

export interface MetaResp {
  has_password: boolean;
  size_cipher: number;
  max_downloads: number | null;
  download_count: number;
  expires_at: string | null;
  unlock_at: string | null;
}

export async function createUpload(server: string, body: CreateBody): Promise<CreateResp> {
  const res = await fetch(`${server}/api/v1/uploads`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
  if (!res.ok) throw new Error(t().errHttp('create upload', res.status));
  return res.json() as Promise<CreateResp>;
}

/** Bytes per PATCH - see apps/web/app/lib/blob-upload.ts for the rationale. */
export const UPLOAD_CHUNK_BYTES = 8 * 1024 * 1024;

const MAX_CHUNK_ATTEMPTS = 5;

/** Statuses worth another go: the server is shedding load, not refusing the
 *  request. 429 is the one to expect, because splitting a transfer into chunks
 *  multiplies how many requests it costs against a per-second limit. */
const RETRYABLE_STATUS = new Set([429, 500, 502, 503, 504]);

/** `Retry-After` in seconds or as an HTTP date, in ms. */
function retryAfterMs(header: string | null): number | undefined {
  if (!header) return undefined;
  const secs = Number(header);
  if (Number.isFinite(secs)) return Math.max(0, secs * 1000);
  const at = Date.parse(header);
  return Number.isNaN(at) ? undefined : Math.max(0, at - Date.now());
}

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

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/**
 * Upload the ciphertext as a series of bounded PATCHes rather than one PUT.
 * A single request body is capped by whatever fronts the server (Cloudflare
 * stops at 100 MB), and a drop mid-transfer would otherwise cost the lot.
 */
export async function putBlobChunked(
  server: string,
  id: string,
  uploadToken: string,
  source: ReadableStream<Uint8Array>,
  onProgress?: (bytesSent: number) => void,
  chunkBytes: number = UPLOAD_CHUNK_BYTES,
): Promise<void> {
  const url = `${server}/api/v1/uploads/${id}/blob`;

  const sendChunk = async (offset: number, body: Uint8Array, isFinal: boolean): Promise<void> => {
    let lastError: unknown;
    let waitMs = 0;
    for (let attempt = 0; attempt < MAX_CHUNK_ATTEMPTS; attempt++) {
      if (waitMs > 0) await sleep(waitMs);
      waitMs = 500 * 2 ** attempt; // backoff for the next round, unless overridden
      try {
        const res = await fetch(url, {
          method: 'PATCH',
          headers: {
            authorization: `Bearer ${uploadToken}`,
            'content-type': 'application/octet-stream',
            'upload-offset': String(offset),
            'upload-complete': isFinal ? '?1' : '?0',
          },
          // undici accepts a Uint8Array body; the DOM BodyInit type does not
          // list it.
          body: body as unknown as BodyInit,
        });
        if (res.status === 204) return;
        if (res.status === 409) {
          // Benign case: a retry of a chunk whose 204 was lost. The server
          // already holds these bytes, so carry on from where it says it is.
          const at = Number(res.headers.get('upload-offset'));
          if (at === offset + body.length) return;
          throw new Error(t().errHttp('blob upload (out of sync)', res.status));
        }
        if (RETRYABLE_STATUS.has(res.status)) {
          // Retry-After is a floor, not a replacement for the backoff.
          // tower_governor reports any sub-second wait as `0`, and obeying that
          // literally spends the whole attempt budget in a few milliseconds
          // without ever letting quota accrue.
          const after = retryAfterMs(res.headers.get('retry-after'));
          if (after !== undefined) waitMs = Math.max(waitMs, after);
          lastError = new Error(t().errHttp('blob upload', res.status));
          continue;
        }
        throw new Error(t().errHttp('blob upload', res.status));
      } catch (e) {
        // fetch rejects with TypeError on network faults - the only other
        // failure class a retry can fix.
        if (!(e instanceof TypeError)) throw e;
        lastError = e;
      }
    }
    throw lastError instanceof Error ? lastError : new Error(t().errHttp('blob upload', 0));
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
      if (r.done) drained = true;
      else {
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
        onProgress?.(offset);
      }
    }
    // Empty payload, or one ending exactly on a chunk boundary, still needs a
    // request carrying the completion flag.
    if (!sentFinal) await sendChunk(offset, new Uint8Array(0), true);
  } finally {
    reader.releaseLock();
  }
}

export async function getHeader(server: string, id: string): Promise<Uint8Array> {
  const res = await fetch(`${server}/api/v1/dl/${id}`);
  if (res.status === 410) throw new Error(t().errGone);
  if (!res.ok) throw new Error(t().errHttp('fetch header', res.status));
  return new Uint8Array(await res.arrayBuffer());
}

export async function getMeta(server: string, id: string): Promise<MetaResp> {
  const res = await fetch(`${server}/api/v1/dl/${id}/meta`);
  if (res.status === 410) throw new Error(t().errGone);
  if (!res.ok) throw new Error(t().errHttp('fetch meta', res.status));
  return res.json() as Promise<MetaResp>;
}

export async function downloadBlobStream(
  server: string,
  id: string,
  bearer: string,
  sessionId: string,
): Promise<ReadableStream<Uint8Array>> {
  const res = await fetch(`${server}/api/v1/dl/${id}/blob`, {
    headers: { authorization: `Bearer ${bearer}`, 'x-download-session': sessionId },
  });
  if (res.status === 401) throw new Error(t().errUnauthorized);
  if (res.status === 410) throw new Error(t().errGone);
  if (res.status === 423) throw new Error(t().errLocked);
  if (!res.ok) throw new Error(t().errHttp('download', res.status));
  if (!res.body) throw new Error(t().errHttp('download', res.status));
  return res.body as ReadableStream<Uint8Array>;
}

export async function getStatus(server: string, id: string, ownerToken: string): Promise<unknown> {
  const res = await fetch(`${server}/api/v1/uploads/${id}/status`, {
    headers: { authorization: `Bearer ${ownerToken}` },
  });
  if (!res.ok) throw new Error(t().errHttp('status', res.status));
  return res.json();
}

export async function revoke(server: string, id: string, ownerToken: string): Promise<void> {
  const res = await fetch(`${server}/api/v1/uploads/${id}`, {
    method: 'DELETE',
    headers: { authorization: `Bearer ${ownerToken}` },
  });
  if (res.status !== 204 && res.status !== 404) throw new Error(t().errHttp('revoke', res.status));
}
