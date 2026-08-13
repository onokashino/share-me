import { describe, it, expect, vi, afterEach } from 'vitest';
import { putBlobChunked } from './blob-upload';

const CHUNK = 16;

type Sent = { offset: number; final: boolean; body: Uint8Array };

/** Stand-in server that records what it was handed. `reply` can override the
 *  response for a given call index to simulate faults. */
function fakeServer(reply?: (call: number, sent: Sent) => Response | Error | undefined) {
  const sent: Sent[] = [];
  const fetchMock = vi.fn(async (_url: string, init: RequestInit) => {
    const headers = init.headers as Record<string, string>;
    const record: Sent = {
      offset: Number(headers['Upload-Offset']),
      final: headers['Upload-Complete'] === '?1',
      body: new Uint8Array(init.body as unknown as ArrayBufferLike & Uint8Array),
    };
    sent.push(record);
    const override = reply?.(sent.length - 1, record);
    if (override instanceof Error) throw override;
    if (override) return override;
    return new Response(null, { status: 204 });
  });
  vi.stubGlobal('fetch', fetchMock);
  return { sent, fetchMock };
}

function streamOf(bytes: Uint8Array, pieces = 1): ReadableStream<Uint8Array> {
  const size = Math.ceil(bytes.length / pieces) || 1;
  let at = 0;
  return new ReadableStream<Uint8Array>({
    pull(ctrl) {
      if (at >= bytes.length) {
        ctrl.close();
        return;
      }
      ctrl.enqueue(bytes.subarray(at, at + size));
      at += size;
    },
  });
}

function reassemble(sent: Sent[]): Uint8Array {
  const total = sent.reduce((n, s) => n + s.body.length, 0);
  const out = new Uint8Array(total);
  let at = 0;
  for (const s of sent) {
    out.set(s.body, at);
    at += s.body.length;
  }
  return out;
}

afterEach(() => vi.unstubAllGlobals());

describe('putBlobChunked', () => {
  it('slices into offset-contiguous chunks that reassemble to the original', async () => {
    const payload = new Uint8Array(CHUNK * 3 + 5).map((_, i) => i % 251);
    const { sent } = fakeServer();

    // Feed the stream in pieces that do not line up with the chunk size, so the
    // uploader has to do real buffering rather than pass reads straight through.
    await putBlobChunked('id', 'tok', streamOf(payload, 7), payload.length, () => {}, undefined, CHUNK);

    expect(sent.length).toBe(4);
    expect(sent.map((s) => s.offset)).toEqual([0, CHUNK, CHUNK * 2, CHUNK * 3]);
    expect(sent.slice(0, 3).every((s) => s.body.length === CHUNK)).toBe(true);
    expect(reassemble(sent)).toEqual(payload);
  });

  it('flags exactly one chunk as final, and it is the last', async () => {
    const payload = new Uint8Array(CHUNK * 2 + 1);
    const { sent } = fakeServer();

    await putBlobChunked('id', 'tok', streamOf(payload, 3), payload.length, () => {}, undefined, CHUNK);

    expect(sent.filter((s) => s.final).length).toBe(1);
    expect(sent[sent.length - 1].final).toBe(true);
  });

  it('sends a trailing empty chunk when the payload ends on a chunk boundary', async () => {
    const payload = new Uint8Array(CHUNK * 2);
    const { sent } = fakeServer();

    await putBlobChunked('id', 'tok', streamOf(payload, 2), payload.length, () => {}, undefined, CHUNK);

    // Without this the server would never be told the upload is complete.
    expect(sent.length).toBe(3);
    expect(sent[2]).toMatchObject({ offset: CHUNK * 2, final: true });
    expect(sent[2].body.length).toBe(0);
  });

  it('commits an empty payload with a single final chunk', async () => {
    const { sent } = fakeServer();

    await putBlobChunked('id', 'tok', streamOf(new Uint8Array(0)), 0, () => {}, undefined, CHUNK);

    expect(sent).toHaveLength(1);
    expect(sent[0]).toMatchObject({ offset: 0, final: true });
  });

  it('retries a chunk after a network fault instead of failing the transfer', async () => {
    // Under one chunk, so the whole transfer is a single request plus its retry.
    const payload = new Uint8Array(CHUNK - 4);
    // fetch signals network faults as TypeError; the second attempt succeeds.
    const { sent } = fakeServer((call) => (call === 0 ? new TypeError('network') : undefined));

    await putBlobChunked('id', 'tok', streamOf(payload), payload.length, () => {}, undefined, CHUNK);

    expect(sent.length).toBe(2);
    expect(sent[0].offset).toBe(0);
    expect(sent[1].offset).toBe(0);
  });

  it('retries a rate-limited chunk instead of failing the upload', async () => {
    // Chunking multiplies the request count, so a per-second limit is easy to
    // trip. A 429 must not cost the whole transfer.
    const payload = new Uint8Array(CHUNK - 4);
    const { sent } = fakeServer((call) =>
      call === 0 ? new Response(null, { status: 429, headers: { 'Retry-After': '0' } }) : undefined,
    );

    await putBlobChunked('id', 'tok', streamOf(payload), payload.length, () => {}, undefined, CHUNK);

    expect(sent).toHaveLength(2);
    expect(sent[1]).toMatchObject({ offset: 0, final: true });
  });

  it('backs off against a real token bucket, not just a canned 429', async () => {
    // tower_governor reports any sub-second wait as `Retry-After: 0`. A client
    // that obeys that literally retries in a tight loop, spends every attempt
    // in milliseconds and never lets quota accrue, so a canned "429 then 204"
    // fake passes while real uploads fail. Model the bucket instead: a request
    // is only accepted once enough time has passed since the previous attempt.
    const MIN_GAP_MS = 200;
    let last = Date.now();
    const { sent } = fakeServer(() => {
      const now = Date.now();
      const gap = now - last;
      last = now;
      if (gap >= MIN_GAP_MS) return undefined; // accepted
      return new Response(null, { status: 429, headers: { 'Retry-After': '0' } });
    });

    const payload = new Uint8Array(CHUNK - 4);
    await putBlobChunked('id', 'tok', streamOf(payload), payload.length, () => {}, undefined, CHUNK);

    // It got through, and it took more than one attempt to do so.
    expect(sent.length).toBeGreaterThan(1);
    expect(sent[sent.length - 1]).toMatchObject({ offset: 0, final: true });
  });

  it('retries a 503 from a server shedding load', async () => {
    const payload = new Uint8Array(CHUNK - 4);
    const { sent } = fakeServer((call) =>
      call === 0 ? new Response(null, { status: 503, headers: { 'Retry-After': '0' } }) : undefined,
    );

    await putBlobChunked('id', 'tok', streamOf(payload), payload.length, () => {}, undefined, CHUNK);

    expect(sent).toHaveLength(2);
  });

  it('gives up after a bounded number of rate-limited attempts', async () => {
    const { sent } = fakeServer(() => new Response(null, { status: 429, headers: { 'Retry-After': '0' } }));

    // The backoff is deliberately several seconds long, so run it on fake
    // timers rather than making the suite wait it out.
    vi.useFakeTimers();
    try {
      const upload = putBlobChunked(
        'id',
        'tok',
        streamOf(new Uint8Array(CHUNK - 4)),
        CHUNK,
        () => {},
        undefined,
        CHUNK,
      );
      const settled = expect(upload).rejects.toThrow(/HTTP 429/);
      await vi.runAllTimersAsync();
      await settled;
    } finally {
      vi.useRealTimers();
    }

    // Bounded: a permanently rate-limited server must not loop forever.
    expect(sent.length).toBeGreaterThan(1);
    expect(sent.length).toBeLessThanOrEqual(8);
  });

  it('treats a 409 that already accounts for the chunk as delivered', async () => {
    // Not a chunk multiple, so the last request carries real bytes.
    const payload = new Uint8Array(CHUNK * 2 - 4);
    // The first chunk lands but its 204 is lost; the retry gets a 409 whose
    // offset shows the server already holds those bytes.
    const { sent } = fakeServer((call, s) => {
      if (call === 0) return new TypeError('network');
      if (call === 1) {
        return new Response(null, {
          status: 409,
          headers: { 'Upload-Offset': String(s.offset + s.body.length) },
        });
      }
      return undefined;
    });

    await putBlobChunked('id', 'tok', streamOf(payload, 2), payload.length, () => {}, undefined, CHUNK);

    // Recovered without restarting: the upload still advanced past the chunk.
    expect(sent[sent.length - 1].final).toBe(true);
    expect(sent[sent.length - 1].offset).toBe(CHUNK);
  });

  it('fails loudly when the server offset cannot be reconciled', async () => {
    const payload = new Uint8Array(CHUNK * 2);
    const { sent } = fakeServer((call) =>
      call === 0 ? new Response(null, { status: 409, headers: { 'Upload-Offset': '9999' } }) : undefined,
    );

    await expect(
      putBlobChunked('id', 'tok', streamOf(payload, 2), payload.length, () => {}, undefined, CHUNK),
    ).rejects.toThrow(/out of sync/);
    expect(sent).toHaveLength(1);
  });

  it('does not retry an HTTP error that a retry cannot fix', async () => {
    const { sent } = fakeServer(() => new Response(null, { status: 401 }));

    await expect(
      putBlobChunked('id', 'tok', streamOf(new Uint8Array(CHUNK)), CHUNK, () => {}, undefined, CHUNK),
    ).rejects.toThrow(/HTTP 401/);
    expect(sent).toHaveLength(1);
  });

  it('reports progress that ends at 1', async () => {
    const payload = new Uint8Array(CHUNK * 2);
    fakeServer();
    const seen: number[] = [];

    await putBlobChunked('id', 'tok', streamOf(payload, 2), payload.length, (p) => seen.push(p), undefined, CHUNK);

    expect(seen[seen.length - 1]).toBe(1);
    expect(seen.every((p) => p >= 0 && p <= 1)).toBe(true);
  });
});
