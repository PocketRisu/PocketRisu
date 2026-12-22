import { forageStorage } from 'src/ts/globalApi.svelte'
import { language } from 'src/lang'

// Server-side model-preset requests — job-based fetchImpl (Stage 3 of
// .agent/notes/model-preset-server-side-requests.md).
//
// Instead of the browser fetching the provider directly (makeProxiedFetch),
// the client creates a server job (POST /api/model-jobs) and reads the
// provider's raw bytes back through the job's journal stream
// (GET /api/model-jobs/:id/stream). The server keeps consuming the upstream
// even if this client disconnects, so a dropped connection never kills the
// generation — Stage 4's discovery recovers it from the journal.
//
// The returned function is `typeof fetch`-compatible so it drops into the
// adapters' `options.fetchImpl` seam unchanged: the adapter sees a faithful
// provider Response (mirrored upstream status + content-type, byte-identical
// body). Works for streaming and non-streaming alike (non-streaming adapters
// just await response.json(), which drains the same wrapped stream).

/** Job creation was refused with 409 — this chat already has a running job.
 *  Must NOT fall back to the direct path (would double-generate). */
export class ModelJobBusyError extends Error {
    constructor() {
        // Localized: this surfaces to the user as the generation's error text.
        super(language.errors.modelJobBusy)
        this.name = 'ModelJobBusyError'
    }
}

/** Safety rule 1 (끊김 ≠ 완료): the journal stream ended but the server says
 *  the job is still running — the tail connection was lost, NOT the
 *  generation. The message must not be saved as complete; the job keeps
 *  running server-side and discovery (Stage 4) recovers it.
 *
 *  Worded as "still generating, it will resume" rather than as a failure: the
 *  user is looking at what appears to be an error while the generation is in
 *  fact fine, and a re-send would only hit the per-chat job guard (409). */
export class ModelJobConnectionLostError extends Error {
    constructor() {
        super(language.errors.modelJobConnectionLost)
        this.name = 'ModelJobConnectionLostError'
    }
}

export interface JobFetchOptions {
    /** Job key: the real chat.id for main generations (server enforces one
     *  running main job per chat on it). Aux side requests pass their unique
     *  per-request genId here instead — the guard never applies to them. */
    realChatId: string
    /** Owning character id, so the server can enforce one active main job per
     *  character across all of its chats. */
    characterId?: string
    /** Per-request generationId (idempotency key for Stage 4 slot-in). */
    generationId: string
    adapterKind: string
    /** Model id, persisted with the job so a recovered generation can be
     *  logged with the model it actually used. */
    model?: string
    /** User-facing preset/model label stored for recovered message metadata. */
    modelLabel?: string
    inputTokens?: number
    outputTokens?: number
    maxContext?: number
    streaming: boolean
    /** Whether the preset drains streaming into a single text result (so recovery
     *  runs the same post-processing as the live non-streaming path). */
    decoupledStreaming?: boolean
    /** Whether character escapeOutput was active on this request. */
    escapeOutput?: boolean
    /** 'main' = chat generation (recoverable at boot, per-chat guard).
     *  'aux' = pipeline side request (translate / memory / …) riding the job
     *  transport only for its reconnectable stream — relay-only server-side. */
    jobKind?: 'main' | 'aux'
    /** Upstream request timeout, forwarded to the server job. */
    timeoutMs?: number
    /** Base delay of the stream-reattach backoff (default 1000ms). Injectable
     *  so tests do not sleep for real. */
    reconnectBaseDelayMs?: number
    /** Idle timeout (ms) waiting for WebSocket frames or heartbeats (default 45000ms). */
    wsIdleTimeoutMs?: number
    /** Used when job creation fails for infra reasons (network error / 404 /
     *  5xx — older or misbehaving server): the request transparently falls
     *  back to the direct proxied path. NOT used after the job exists. */
    fallbackFetch: typeof fetch
}

// Reattach policy. Attempts are per reconnect cycle (reset once a stream is
// successfully attached); no-progress cycles guard against a pathological
// middlebox that accepts the stream but closes it before new bytes arrive —
// without it that would loop forever against a still-running job.
const RECONNECT_MAX_ATTEMPTS = 5
const RECONNECT_MAX_NO_PROGRESS_CYCLES = 3
const WS_DEFAULT_IDLE_TIMEOUT_MS = 45_000

// Same auth mechanism the /proxy2 path uses (fetchViaProxy2). Shared with
// jobRecovery.ts (all /api/model-jobs endpoints expect it).
export async function authHeader(): Promise<Record<string, string>> {
    const headers: Record<string, string> = { 'risu-auth': await forageStorage.createAuth() }
    const sessionId = await (forageStorage as unknown as { getSessionId?: () => Promise<string> | string }).getSessionId?.()
    if (typeof sessionId === 'string' && sessionId) {
        headers['x-session-id'] = sessionId
    }
    return headers
}

export function makeJobFetch(opts: JobFetchOptions): typeof fetch {
    return (async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
        const url = typeof input === 'string' ? input : input.toString()
        const signal = init?.signal ?? undefined

        const cancelCreatedJobByGenId = () => {
            if (!opts.generationId) return
            void (async () => {
                const listed = await fetch('/api/model-jobs?active=1', { headers: await authHeader() })
                const { jobs } = await listed.json() as { jobs?: { id: string, chatId?: string, generationId?: string }[] }
                const own = jobs?.find((job) => job.generationId === opts.generationId && job.chatId === opts.realChatId)
                if (own) await fetch(`/api/model-jobs/${encodeURIComponent(own.id)}`, { method: 'DELETE', headers: await authHeader() })
            })().catch(() => {})
        }

        if (signal?.aborted) {
            throw new DOMException('The operation was aborted.', 'AbortError')
        }

        // 1. Create the job. Infra failures fall back to the direct path;
        //    409 (chat already generating) must surface, never fall back.
        let created: Response
        try {
            created = await fetch('/api/model-jobs', {
                method: 'POST',
                headers: { 'content-type': 'application/json', ...await authHeader() },
                body: JSON.stringify({
                    targetUrl: url,
                    method: init?.method ?? 'POST',
                    headers: (init?.headers as Record<string, string>) ?? {},
                    body: typeof init?.body === 'string' ? init.body : undefined,
                    chatId: opts.realChatId,
                    characterId: opts.characterId,
                    generationId: opts.generationId,
                    adapterKind: opts.adapterKind,
                    model: opts.model,
                    modelLabel: opts.modelLabel,
                    inputTokens: opts.inputTokens,
                    outputTokens: opts.outputTokens,
                    maxContext: opts.maxContext,
                    kind: opts.jobKind ?? 'main',
                    streaming: opts.streaming,
                    decoupledStreaming: opts.decoupledStreaming === true,
                    escapeOutput: opts.escapeOutput === true,
                    timeoutMs: opts.timeoutMs,
                }),
                signal,
            })
        } catch (err) {
            if (signal?.aborted) {
                cancelCreatedJobByGenId()
                throw err
            }
            console.warn('[ModelJob] job creation failed, falling back to direct request path', err)
            return opts.fallbackFetch(input, init)
        }
        let jobId: string
        let wsStream = false
        if (created.status === 409) {
            // The chat already has a running job. If it is THIS generation's
            // own job (the previous attempt lost its stream before the
            // upstream answered — a gateway 504 in front of a slow-first-byte
            // model, or a killed tab — and the send pipeline retried), attach
            // to it instead of failing: the journal replays from byte 0, so
            // the retry resumes the generation in place. A job of another
            // generation is a genuine conflict and must surface (issue #87).
            let busy: { jobId?: string, generationId?: string, wsStream?: boolean } = {}
            try { busy = await created.json() } catch { /* body optional */ }
            if (!busy.jobId || busy.generationId !== opts.generationId) {
                throw new ModelJobBusyError()
            }
            console.warn('[ModelJob] chat busy with this generation\'s own job, reattaching', busy.jobId)
            jobId = busy.jobId
            wsStream = busy.wsStream === true
        } else if (!created.ok) {
            console.warn('[ModelJob] job creation rejected (', created.status, '), falling back to direct request path')
            return opts.fallbackFetch(input, init)
        } else {
            try {
                const createdData = await created.json() as { jobId: string, wsStream?: boolean }
                jobId = createdData.jobId
                wsStream = createdData.wsStream === true
            } catch (err) {
                // Aborted while the create response was read: the job runs,
                // but its id never arrived. Find it by this generation's id.
                if (signal?.aborted) cancelCreatedJobByGenId()
                throw err
            }
        }

        // Abort propagation: synchronously close any active transport (frees
        // WS/HTTP connection slots immediately), then fire-and-forget DELETE.
        let closeActiveTransport: (() => void) | null = null
        const abortJob = () => {
            try { closeActiveTransport?.() } catch {}
            void (async () => {
                await fetch(`/api/model-jobs/${encodeURIComponent(jobId)}`, { method: 'DELETE', headers: await authHeader() })
            })().catch(() => {})
        }
        signal?.addEventListener('abort', abortJob, { once: true })
        // An abort that landed while the create response was being read has
        // already fired; the listener above would never run for it.
        if (signal?.aborted) abortJob()
        const detach = () => signal?.removeEventListener('abort', abortJob)

        const baseDelay = opts.reconnectBaseDelayMs ?? 1000
        const abortError = () => new DOMException('The operation was aborted.', 'AbortError')
        const sleepAbortable = (ms: number) => new Promise<void>((resolve, reject) => {
            const cleanup = () => {
                clearTimeout(timer)
                signal?.removeEventListener('abort', onAbort)
            }
            const onAbort = () => { cleanup(); reject(abortError()) }
            const timer = setTimeout(() => { cleanup(); resolve() }, ms)
            if (signal?.aborted) { onAbort(); return }
            signal?.addEventListener('abort', onAbort)
        })

        const claim = () => {
            void (async () => {
                await fetch(`/api/model-jobs/${encodeURIComponent(jobId)}/claim`, { method: 'POST', headers: await authHeader() })
            })().catch(() => {})
        }

        const normalizeWsBinary = async (data: unknown): Promise<Uint8Array | null> => {
            if (data instanceof ArrayBuffer) return new Uint8Array(data)
            if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
            if (typeof Blob !== 'undefined' && data instanceof Blob) {
                return new Uint8Array(await data.arrayBuffer())
            }
            return null
        }

        type WsEvent =
            | { type: 'headers', upstreamStatus: number | null, contentType: string }
            | { type: 'chunk', bytes: Uint8Array }
            | { type: 'end', status: string, error?: string }
            | { type: 'closed' }

        const openWsConnection = async (offset: number) => {
            const proto = location.protocol === 'https:' ? 'wss:' : 'ws:'
            const auth = await authHeader()
            const params = new URLSearchParams({
                'risu-auth': auth['risu-auth'] ?? '',
                offset: String(offset),
            })
            const wsUrl = `${proto}//${location.host}/api/model-jobs/${encodeURIComponent(jobId)}/ws?${params.toString()}`
            const ws = new WebSocket(wsUrl)
            ws.binaryType = 'arraybuffer'
            const events: WsEvent[] = []
            const waiters: ((ev: WsEvent) => void)[] = []
            let closed = false
            let msgChain = Promise.resolve()
            const wsIdleTimeoutMs = opts.wsIdleTimeoutMs ?? WS_DEFAULT_IDLE_TIMEOUT_MS
            let idleTimer: ReturnType<typeof setTimeout> | null = null

            const clearIdleTimer = () => {
                if (idleTimer !== null) {
                    clearTimeout(idleTimer)
                    idleTimer = null
                }
            }

            const push = (ev: WsEvent) => {
                if (waiters.length > 0) {
                    waiters.shift()!(ev)
                } else {
                    events.push(ev)
                }
            }
            const finishClosed = () => {
                clearIdleTimer()
                if (!closed) {
                    closed = true
                    push({ type: 'closed' })
                }
            }

            const resetIdleTimer = () => {
                clearIdleTimer()
                if (closed || wsIdleTimeoutMs <= 0) return
                idleTimer = setTimeout(() => {
                    idleTimer = null
                    finishClosed()
                    try {
                        if (ws.readyState === WebSocket.CONNECTING || ws.readyState === WebSocket.OPEN) {
                            ws.close(4000, 'idle timeout')
                        }
                    } catch {}
                }, wsIdleTimeoutMs)
            }

            resetIdleTimer()
            ws.onopen = () => {
                resetIdleTimer()
            }

            ws.onmessage = (ev: MessageEvent) => {
                msgChain = msgChain.then(async () => {
                    if (typeof ev.data === 'string') {
                        try {
                            const parsed = JSON.parse(ev.data) as {
                                type?: string
                                upstreamStatus?: number | null
                                contentType?: string
                                status?: string
                                error?: string
                            }
                            if (parsed?.type === 'ping') {
                                resetIdleTimer()
                                return
                            }
                            if (parsed?.type === 'headers') {
                                resetIdleTimer()
                                push({
                                    type: 'headers',
                                    upstreamStatus: parsed.upstreamStatus ?? null,
                                    contentType: parsed.contentType || 'application/octet-stream',
                                })
                            } else if (parsed?.type === 'end') {
                                resetIdleTimer()
                                push({
                                    type: 'end',
                                    status: parsed.status ?? 'done',
                                    error: parsed.error,
                                })
                            }
                        } catch { /* ignore malformed frame */ }
                    } else {
                        const bytes = await normalizeWsBinary(ev.data)
                        if (bytes && bytes.length > 0) {
                            resetIdleTimer()
                            push({ type: 'chunk', bytes })
                        }
                    }
                }).catch(() => {
                    close()
                })
            }
            ws.onerror = () => {
                msgChain = msgChain.then(() => {
                    // Some mock WebSockets only fire error without close.
                    if (ws.readyState >= WebSocket.CLOSING) {
                        finishClosed()
                    }
                }).catch(() => {
                    finishClosed()
                })
            }
            ws.onclose = () => {
                msgChain = msgChain.then(finishClosed).catch(finishClosed)
            }

            const close = () => {
                finishClosed()
                try {
                    if (ws.readyState === WebSocket.CONNECTING || ws.readyState === WebSocket.OPEN) {
                        ws.close(1000, 'closed')
                    }
                } catch {}
            }

            const next = (): Promise<WsEvent> => {
                if (events.length > 0) {
                    return Promise.resolve(events.shift()!)
                }
                if (closed) {
                    return Promise.resolve({ type: 'closed' })
                }
                return new Promise<WsEvent>((resolve) => {
                    waiters.push(resolve)
                })
            }

            closeActiveTransport = close
            return { next, close }
        }

        const raceAbort = <T>(p: Promise<T>): Promise<T> => {
            if (!signal) return p
            if (signal.aborted) return Promise.reject(abortError())
            return new Promise<T>((resolve, reject) => {
                const onAbort = () => reject(abortError())
                signal.addEventListener('abort', onAbort, { once: true })
                p.then(
                    (val) => { signal.removeEventListener('abort', onAbort); resolve(val) },
                    (err) => { signal.removeEventListener('abort', onAbort); reject(err) },
                )
            })
        }

        const canUseWs = wsStream
            && typeof WebSocket === 'function'
            && typeof location !== 'undefined'
            && (location.protocol === 'http:' || location.protocol === 'https:')

        if (canUseWs) {
            let wsConn = await openWsConnection(0)
            let initialEvent: WsEvent
            try {
                initialEvent = await raceAbort(wsConn.next())
            } catch (err) {
                wsConn.close()
                closeActiveTransport = null
                detach()
                throw err
            }
            if (initialEvent.type === 'headers') {
                if (initialEvent.upstreamStatus == null) {
                    wsConn.close()
                    closeActiveTransport = null
                    detach()
                    claim()
                    throw new TypeError('model job upstream connection failed')
                }
                let bytesDelivered = 0
                let progressSinceAttach = true
                let noProgressCycles = 0
                let cancelled = false

                const tryWsReattach = async (): Promise<boolean> => {
                    if (progressSinceAttach) {
                        noProgressCycles = 0
                    } else if (++noProgressCycles >= RECONNECT_MAX_NO_PROGRESS_CYCLES) {
                        return false
                    }
                    for (let attempt = 0; attempt < RECONNECT_MAX_ATTEMPTS; attempt++) {
                        let nextConn: Awaited<ReturnType<typeof openWsConnection>> | null = null
                        let adopted = false
                        try {
                            await sleepAbortable(baseDelay * 2 ** attempt)
                            nextConn = await openWsConnection(bytesDelivered)
                            if (signal?.aborted) {
                                return false
                            }
                            const ev0 = await raceAbort(nextConn.next())
                            if (ev0.type === 'headers' && ev0.upstreamStatus != null && !signal?.aborted) {
                                wsConn = nextConn
                                adopted = true
                                progressSinceAttach = false
                                return true
                            }
                        } catch {
                            if (signal?.aborted) return false
                        } finally {
                            if (nextConn && !adopted) {
                                nextConn.close()
                            }
                        }
                    }
                    return false
                }

                const wsWrapped = new ReadableStream<Uint8Array>({
                    async pull(controller) {
                        while (true) {
                            let ev: WsEvent
                            try {
                                ev = await raceAbort(wsConn.next())
                            } catch (err) {
                                wsConn.close()
                                closeActiveTransport = null
                                detach()
                                throw err
                            }
                            if (ev.type === 'chunk') {
                                bytesDelivered += ev.bytes.length
                                progressSinceAttach = true
                                controller.enqueue(ev.bytes)
                                return
                            }
                            if (ev.type === 'end') {
                                wsConn.close()
                                closeActiveTransport = null
                                detach()
                                if (ev.status === 'done') {
                                    claim()
                                    controller.close()
                                    return
                                }
                                if (ev.status === 'failed') {
                                    claim()
                                }
                                controller.error(new Error(ev.error ?? `model job ${ev.status}`))
                                return
                            }
                            // WS closed unexpectedly before 'end'.
                            closeActiveTransport = null
                            if (signal?.aborted || cancelled) {
                                detach()
                                throw abortError()
                            }
                            let job: { status?: string, error?: string, bytes?: number, bytesWritten?: number } | null = null
                            try {
                                const res = await fetch(`/api/model-jobs/${encodeURIComponent(jobId)}`, { headers: await authHeader() })
                                if (res.ok) job = await res.json()
                            } catch {}
                            const totalBytes = typeof job?.bytes === 'number'
                                ? job.bytes
                                : typeof job?.bytesWritten === 'number'
                                    ? job.bytesWritten
                                    : null
                            if (job?.status === 'done' && totalBytes !== null && totalBytes <= bytesDelivered) {
                                detach()
                                claim()
                                controller.close()
                                return
                            }
                            if (job?.status === 'failed' || job?.status === 'aborted') {
                                detach()
                                if (job.status === 'failed') claim()
                                controller.error(new Error(job.error ?? `model job ${job.status}`))
                                return
                            }
                            if (await tryWsReattach()) continue
                            detach()
                            if (signal?.aborted) throw abortError()
                            controller.error(new ModelJobConnectionLostError())
                            return
                        }
                    },
                    cancel() {
                        cancelled = true
                        closeActiveTransport = null
                        detach()
                        wsConn.close()
                    },
                })
                return new Response(wsWrapped, {
                    status: Number(initialEvent.upstreamStatus),
                    headers: { 'content-type': initialEvent.contentType },
                })
            } else if (initialEvent.type === 'end') {
                wsConn.close()
                closeActiveTransport = null
                detach()
                if (initialEvent.status === 'done' || initialEvent.status === 'failed') claim()
                throw new Error(initialEvent.error ?? `model job ${initialEvent.status}`)
            }
            // WS failed before 'headers' arrived: fall through to HTTP /stream.
            wsConn.close()
            closeActiveTransport = null
        }

        // 2. Attach to the journal stream over HTTP (replay from byte 0 + live tail).
        //
        // Retried with the same backoff policy as mid-stream reattach: the
        // dominant mobile pattern is "send, then background the tab" — the tab
        // freezes with this fetch in flight and it rejects the moment the tab
        // resumes, while the radio may take several more seconds to come back.
        // The job is already running server-side and the journal replays from
        // byte 0 on every attach, so attaching late loses nothing. Only fetch
        // REJECTIONS (network-level) and responses that did not come from our
        // server retry — a reverse proxy in front of the server answers with
        // its own 502/504 when the pre-header wait (a thinking model's first
        // byte) outlasts its idle timeout, and that is a transport failure,
        // not the server's answer (issue #87). Our own stream responses always
        // carry x-model-job-id, so a response without it is a middlebox; 404
        // stays definitive (the job is gone). On exhaustion this is a lost
        // connection, not a lost generation — surface the same
        // ModelJobConnectionLostError the mid-stream path uses (recovery picks
        // the job up at the next return), never the raw TypeError.

        let streamRes: Response | null = null
        for (let attempt = 0; attempt < RECONNECT_MAX_ATTEMPTS; attempt++) {
            try {
                if (attempt > 0) {
                    await sleepAbortable(baseDelay * 2 ** (attempt - 1))
                }
                const res = await fetch(`/api/model-jobs/${encodeURIComponent(jobId)}/stream`, { headers: await authHeader(), signal })
                // Gateway-shaped statuses only (502/503/504, Cloudflare 52x,
                // 408): a headerless 4xx/500 can also be the server's own
                // auth/handler error and must stay definitive.
                if (!res.headers.has('x-model-job-id') && (res.status === 408 || res.status >= 502)) {
                    console.warn('[ModelJob] stream attach answered by an intermediary (', res.status, '), retrying')
                    continue
                }
                streamRes = res
                break
            } catch (err) {
                if (signal?.aborted) {
                    detach()
                    throw err
                }
            }
        }
        if (streamRes === null) {
            detach()
            throw new ModelJobConnectionLostError()
        }
        const upstreamStatus = streamRes.headers.get('x-model-job-upstream-status')
        if (!streamRes.ok || upstreamStatus === null || !streamRes.body) {
            // Upstream never connected (or the stream endpoint failed) —
            // behave like a fetch network failure so the adapters' existing
            // network-error handling applies unchanged. Claim a pre-header
            // failure so recovery doesn't insert a duplicate error later.
            detach()
            if (streamRes.headers.get('x-model-job-status') === 'failed') {
                claim()
            }
            throw new TypeError('model job upstream connection failed')
        }

        // 3. Wrap the body: an ended HTTP stream does NOT prove completion
        //    (safety rule 1). On end, confirm with the job record and only
        //    close cleanly when the server says 'done'.
        //
        //    While the job is still RUNNING, an ended/broken tail is a lost
        //    connection, not a lost generation — the journal replays from byte
        //    0 on every attach, so this reattaches with backoff and skips the
        //    bytes already delivered. The consumer (adapter parser, and every
        //    await up the send pipeline) never sees the gap: a network blip
        //    mid-send resumes in place instead of failing the send. Only when
        //    reattach attempts are exhausted does the stream error with
        //    ModelJobConnectionLostError (recovery then takes over at the next
        //    return/boot for main jobs).
        let reader = streamRes.body.getReader()
        closeActiveTransport = () => { void reader.cancel().catch(() => {}) }
        let bytesDelivered = 0
        let skipRemaining = 0
        let progressSinceAttach = true // first attach counts as progress
        let noProgressCycles = 0

        // Re-attach to the journal stream. True = a fresh reader is installed
        // (replay from 0; skip what was already delivered). False = job gone
        // (404), attempts exhausted, or aborted — caller gives up.
        const tryReattach = async (): Promise<boolean> => {
            if (progressSinceAttach) {
                noProgressCycles = 0
            } else if (++noProgressCycles >= RECONNECT_MAX_NO_PROGRESS_CYCLES) {
                return false
            }
            for (let attempt = 0; attempt < RECONNECT_MAX_ATTEMPTS; attempt++) {
                try {
                    await sleepAbortable(baseDelay * 2 ** attempt)
                    const res = await fetch(`/api/model-jobs/${encodeURIComponent(jobId)}/stream`, { headers: await authHeader(), signal })
                    if (res.status === 404) return false // job rotated/deleted
                    if (!res.ok || !res.body) continue
                    if (streamRes!.headers.has('x-model-job-id') && res.headers.get('x-model-job-id') !== jobId) {
                        void res.body.cancel().catch(() => {})
                        continue
                    }
                    reader = res.body.getReader()
                    closeActiveTransport = () => { void reader.cancel().catch(() => {}) }
                    skipRemaining = bytesDelivered
                    progressSinceAttach = false
                    return true
                } catch {
                    if (signal?.aborted) return false
                }
            }
            return false
        }

        const wrapped = new ReadableStream<Uint8Array>({
            async pull(controller) {
                while (true) {
                    let read: ReadableStreamReadResult<Uint8Array>
                    try {
                        read = await reader.read()
                    } catch (err) {
                        if (signal?.aborted) { detach(); throw err }
                        // Mid-stream network error — same treatment as a
                        // premature end while running: reattach.
                        if (await tryReattach()) continue
                        detach()
                        if (signal?.aborted) throw abortError()
                        throw new ModelJobConnectionLostError()
                    }
                    if (!read.done) {
                        let chunk = read.value
                        if (skipRemaining > 0) {
                            // Replayed prefix we already handed out.
                            if (chunk.length <= skipRemaining) {
                                skipRemaining -= chunk.length
                                continue
                            }
                            chunk = chunk.subarray(skipRemaining)
                            skipRemaining = 0
                        }
                        bytesDelivered += chunk.length
                        progressSinceAttach = true
                        controller.enqueue(chunk)
                        return
                    }
                    // Stream ended.
                    if (signal?.aborted) {
                        // Local abort raced the stream end — surface the abort.
                        detach()
                        throw abortError()
                    }
                    let job: { status?: string, error?: string, bytes?: number } | null = null
                    try {
                        const res = await fetch(`/api/model-jobs/${encodeURIComponent(jobId)}`, { headers: await authHeader() })
                        if (res.ok) job = await res.json()
                    } catch {
                        // Status check unreachable — same as a lost tail; the
                        // reattach path below covers it.
                    }
                    if (job?.status === 'done' && skipRemaining === 0 && (typeof job.bytes !== 'number' || bytesDelivered >= job.bytes)) {
                        detach()
                        controller.close()
                        // Claim fire-and-forget: marks the job as collected so
                        // Stage 4's discovery skips it. The tiny crash window
                        // before the claim lands is covered by genId idempotency.
                        claim()
                        return
                    }
                    if (job?.status === 'failed' || job?.status === 'aborted') {
                        detach()
                        if (job.status === 'failed') {
                            // The user sees this failure live — claim it so the
                            // next boot's discovery doesn't insert a duplicate
                            // error into the chat. ('aborted' is excluded from
                            // the unclaimed list; nothing to do.)
                            claim()
                        }
                        controller.error(new Error(job.error ?? `model job ${job.status}`))
                        return
                    }
                    // Still 'running' (or status unknown): the tail was lost,
                    // not the generation — reattach and resume in place.
                    if (await tryReattach()) continue
                    detach()
                    if (signal?.aborted) throw abortError()
                    controller.error(new ModelJobConnectionLostError())
                    return
                }
            },
            cancel(reason) {
                closeActiveTransport = null
                detach()
                return reader.cancel(reason)
            },
        })
        return new Response(wrapped, {
            status: Number(upstreamStatus),
            headers: { 'content-type': streamRes.headers.get('content-type') ?? 'application/octet-stream' },
        })
    }) as typeof fetch
}
