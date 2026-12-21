'use strict';

// Model jobs: durable server-side relay for model-preset LLM requests.
// The server is a RECORDER — it makes the upstream HTTP request, streams the
// response bytes to the client unchanged, and appends the same bytes to an
// append-only on-disk journal. It never parses SSE/JSON response content;
// interpretation always happens in the client's existing parsers. A client
// that disconnects mid-generation can later replay the journal from byte 0
// (+ live tail while the job is still running) to recover the response.
// See .agent/notes/model-preset-server-side-requests.md (v2 design).

const Database = require('better-sqlite3');
const path = require('path');
const fs = require('fs');
const fsp = require('fs/promises');
const nodeCrypto = require('crypto');
const { once } = require('events');
const express = require('express');
const { rateLimit } = require('express-rate-limit');
const { WebSocketServer } = require('ws');
const { setTimeout: sleep } = require('timers/promises');
const {
    normalizeForwardHeaders,
    isSafeIdentifier,
    resolvePathInsideDir,
    validateOutboundTargetUrl,
    requestSafeUpstreamStream,
} = require('./utils.cjs');

const MODEL_JOB_DEFAULT_TIMEOUT_MS = 600000;
const MODEL_JOB_MAX_TIMEOUT_MS = 3600000;
const MODEL_JOB_MAX_JOURNAL_BYTES = 256 * 1024 * 1024;
// Fallback wake-up for tail readers; normally the per-job notify list wakes
// them immediately after each journal write, so this only guards edge races.
const MODEL_JOB_TAIL_FALLBACK_MS = 1000;
const MODEL_JOB_CLEANUP_INTERVAL_MS = 10 * 60 * 1000;
const MODEL_JOB_MAX_RETAINED_TERMINAL = 50;
const MODEL_JOB_MAX_RETAINED_AGE_MS = 7 * 24 * 60 * 60 * 1000;
const MODEL_JOB_MAX_ACTIVE_JOBS = 64;
const MAX_PENDING_SENDS = 1000;

const TERMINAL_STATUSES = ['done', 'failed', 'aborted'];

function normalizeTimeoutMs(timeoutMs) {
    const parsed = Math.floor(Number(timeoutMs));
    if (!Number.isFinite(parsed) || parsed < 1) {
        return MODEL_JOB_DEFAULT_TIMEOUT_MS;
    }
    if (parsed > MODEL_JOB_MAX_TIMEOUT_MS) {
        return MODEL_JOB_MAX_TIMEOUT_MS;
    }
    return parsed;
}

// Shared strip-list from utils.cjs normalizeForwardHeaders (risu-auth and
// hop-by-hop headers), plus two model-job extras: keys are lowercased BEFORE
// stripping (so e.g. `Risu-Auth` cannot slip past the lowercase strip-set),
// and `accept-encoding: identity` is forced so upstream sends plain bytes —
// the journal must be replayable without a decompression step, and the
// recorder never transforms what it records.
function normalizeUpstreamHeaders(input) {
    if (!input || typeof input !== 'object' || Array.isArray(input)) {
        input = {};
    }
    const lowered = {};
    for (const [key, value] of Object.entries(input)) {
        if (typeof key !== 'string') continue;
        if (typeof value === 'string') {
            lowered[key.toLowerCase()] = value;
        }
    }
    const normalized = normalizeForwardHeaders(lowered);
    normalized['accept-encoding'] = 'identity';
    return normalized;
}

// Native http/https request with abort support, pinned DNS lookup, SSRF
// validation, and no automatic redirect following (maxRedirects defaults to 0).
// Mirrors requestLocalTargetStream in server.cjs (raw bytes, no implicit
// decompression like Node's fetch) and disables TCP keepalive on the socket
// (PR #95) so long-thinking models survive middlebox idle timeouts.
function requestUpstreamStream(targetUrl, arg = {}) {
    return requestSafeUpstreamStream(targetUrl, {
        ...arg,
        disableKeepAlive: true,
        maxRedirects: arg.maxRedirects ?? 0,
        abortMessage: 'Model job aborted',
    });
}

// Factory bound to a save directory. server.cjs wires the real save/ path;
// tests wire a temp dir. Metadata lives in its own SQLite file
// (save/model-jobs.db) rather than logs.db — the logs module opens its DB at
// module load against process.cwd(), and job metadata has a different
// lifecycle (rotation by job, not by row count), so a dedicated file keeps
// the two domains independent and testable.
function createModelJobs(opts = {}) {
    const saveDir = opts.saveDir || path.join(process.cwd(), 'save');
    const getAllowedPrivateOrigins = typeof opts.getAllowedPrivateOrigins === 'function'
        ? opts.getAllowedPrivateOrigins
        : null;
    const getExcludedLoopbackPorts = typeof opts.getExcludedLoopbackPorts === 'function'
        ? opts.getExcludedLoopbackPorts
        : null;
    const dnsLookup = typeof opts.lookup === 'function' ? opts.lookup : undefined;
    const wsHeartbeatMs = Number.isFinite(opts.wsHeartbeatMs) && opts.wsHeartbeatMs > 0
        ? Math.floor(opts.wsHeartbeatMs)
        : 20_000;
    const enforcePrivateMode = (filePath, mode) => {
        if (process.platform === 'win32') return;
        try {
            if (!fs.lstatSync(filePath).isSymbolicLink()) {
                fs.chmodSync(filePath, mode);
            }
        } catch {}
    };
    const enforceSqlitePrivateModes = (sqlitePath) => {
        enforcePrivateMode(sqlitePath, 0o600);
        enforcePrivateMode(`${sqlitePath}-wal`, 0o600);
        enforcePrivateMode(`${sqlitePath}-shm`, 0o600);
    };

    const journalDir = path.join(saveDir, 'model-jobs');
    fs.mkdirSync(journalDir, { recursive: true, mode: 0o700 });
    enforcePrivateMode(journalDir, 0o700);

    const dbPath = path.join(saveDir, 'model-jobs.db');
    const db = new Database(dbPath);
    enforceSqlitePrivateModes(dbPath);
    db.pragma('journal_mode = WAL');
    db.pragma('synchronous = NORMAL');
    db.pragma('busy_timeout = 5000');

    // SECURITY: no target URL, no request headers, no request body in this
    // schema — auth material lives only in memory for the lifetime of the
    // upstream request. Only non-sensitive job metadata is persisted.
    //
    // `kind`: 'main' = a chat generation. Its journal decodes to a chat message,
    // so it participates in boot recovery and the per-chat single-job guard.
    // 'aux' = a pipeline side request (translate / memory summarization / …)
    // riding the job transport ONLY for its reconnectable stream: relay-only,
    // excluded from recovery lists (its journal is NOT a chat message) and from
    // the per-chat guard (aux runs sequentially within a send anyway).
    db.exec(`
        CREATE TABLE IF NOT EXISTS model_jobs (
            id TEXT PRIMARY KEY,
            chat_id TEXT NOT NULL,
            character_id TEXT,
            generation_id TEXT,
            adapter_kind TEXT,
            model TEXT,
            model_label TEXT,
            target_origin TEXT,
            kind TEXT NOT NULL DEFAULT 'main',
            streaming INTEGER NOT NULL DEFAULT 0,
            decoupled_streaming INTEGER NOT NULL DEFAULT 0,
            escape_output INTEGER NOT NULL DEFAULT 0,
            input_tokens INTEGER,
            output_tokens INTEGER,
            max_context INTEGER,
            status TEXT NOT NULL,
            upstream_status INTEGER,
            content_type TEXT,
            error TEXT,
            created_at INTEGER NOT NULL,
            ended_at INTEGER,
            bytes INTEGER NOT NULL DEFAULT 0,
            claimed INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_model_jobs_chat ON model_jobs(chat_id, status);
    `);
    // Pre-`kind` databases (feature-branch builds only; never shipped): add the
    // column in place. Errors mean it already exists.
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'main'`);
    } catch { /* column already present */ }
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN character_id TEXT`);
    } catch { /* column already present */ }
    db.exec(`CREATE INDEX IF NOT EXISTS idx_model_jobs_char ON model_jobs(character_id, status);`);
    // Added for request-log parity on recovered jobs. `target_origin` is
    // origin+pathname ONLY — the query string is dropped because that is where
    // Gemini and query-auth profiles carry the API key, so the SECURITY rule
    // above (no credentials at rest) still holds.
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN model TEXT`);
    } catch { /* column already present */ }
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN target_origin TEXT`);
    } catch { /* column already present */ }
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN model_label TEXT`);
    } catch { /* column already present */ }
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN input_tokens INTEGER`);
    } catch { /* column already present */ }
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN output_tokens INTEGER`);
    } catch { /* column already present */ }
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN max_context INTEGER`);
    } catch { /* column already present */ }
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN decoupled_streaming INTEGER NOT NULL DEFAULT 0`);
    } catch { /* column already present */ }
    try {
        db.exec(`ALTER TABLE model_jobs ADD COLUMN escape_output INTEGER NOT NULL DEFAULT 0`);
    } catch { /* column already present */ }

    // Resumable sends: one tombstone per chat marking "a send was started here
    // and has not concluded". Holds NO pipeline state — the send's durable
    // ingredients live elsewhere (user message in chat data, hypa partials in
    // hypaV3Data, the main response in the job journal). A returning client
    // lists these, applies its idempotency checks, and re-runs the send when
    // the response truly never made it. See the design note §C.
    db.exec(`
        CREATE TABLE IF NOT EXISTS pending_sends (
            chat_id TEXT PRIMARY KEY,
            generation_id TEXT,
            created_at INTEGER NOT NULL
        );
    `);
    enforceSqlitePrivateModes(dbPath);

    const stmtInsert = db.prepare(`
        INSERT INTO model_jobs (id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, decoupled_streaming, escape_output, input_tokens, output_tokens, max_context, status, created_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'running', ?)
    `);
    const stmtGet = db.prepare(`SELECT * FROM model_jobs WHERE id = ?`);
    const stmtRunningForChat = db.prepare(`SELECT id, generation_id FROM model_jobs WHERE chat_id = ? AND status = 'running' AND kind = 'main' LIMIT 1`);
    const stmtRunningForCharacter = db.prepare(`SELECT id, chat_id, generation_id FROM model_jobs WHERE character_id = ? AND status = 'running' AND kind = 'main' LIMIT 1`);
    const stmtSetUpstream = db.prepare(`UPDATE model_jobs SET upstream_status = ?, content_type = ? WHERE id = ?`);
    const stmtFinalize = db.prepare(`UPDATE model_jobs SET status = ?, error = ?, ended_at = ?, bytes = ? WHERE id = ?`);
    const stmtClaim = db.prepare(`UPDATE model_jobs SET claimed = 1 WHERE id = ?`);
    const stmtDelete = db.prepare(`DELETE FROM model_jobs WHERE id = ?`);
    // Recovery views are MAIN-only: an aux journal is not a chat message, so
    // recovering it would insert garbage into a chat (the failure mode the
    // Gemini-cache fetch split fixed — see the design note §8-2).
    const stmtListActive = db.prepare(`SELECT * FROM model_jobs WHERE status = 'running' AND kind = 'main' ORDER BY created_at DESC`);
    // Oldest first: recovery appends each job's message to the chat in the order
    // returned, so newest-first would insert a later reply above an earlier one
    // when more than one unclaimed job piled up for the same chat.
    const stmtListUnclaimed = db.prepare(`
        SELECT * FROM model_jobs WHERE status IN ('done', 'failed') AND claimed = 0 AND kind = 'main' ORDER BY created_at ASC
    `);
    const stmtMarkRunningFailed = db.prepare(`
        UPDATE model_jobs SET status = 'failed', error = ?, ended_at = ? WHERE status = 'running'
    `);
    // Rotation candidates: terminal jobs beyond the retention cap. Keep order
    // is unclaimed-MAIN-first then newest, so OFFSET skips the keepers and
    // returns the eviction set — aux jobs, claimed jobs and the oldest go
    // first. (An unclaimed aux job — client died mid-request — is worthless:
    // nothing ever recovers it, so it must not crowd out unrecovered mains.)
    // An aborted job is never recovered either (the client recovers 'done'
    // and reports 'failed'; the user stopped it), so it gets no priority.
    const stmtTerminalOverflow = db.prepare(`
        SELECT id FROM model_jobs WHERE status IN ('done', 'failed', 'aborted')
        ORDER BY (CASE WHEN claimed = 0 AND kind = 'main' AND status != 'aborted' THEN 0 ELSE 1 END) ASC, ended_at DESC
        LIMIT -1 OFFSET ?
    `);
    // Age expiry only spares unclaimed MAIN rows — a response no client has
    // recovered yet (e.g. offline for a week) is kept until the overflow cap
    // evicts it. Claimed rows, aux jobs and aborted jobs expire by age.
    const stmtTerminalExpired = db.prepare(`
        SELECT id FROM model_jobs WHERE status IN ('done', 'failed', 'aborted') AND (claimed = 1 OR kind = 'aux' OR status = 'aborted') AND ended_at < ?
    `);
    const stmtPendingUpsert = db.prepare(`
        INSERT INTO pending_sends (chat_id, generation_id, created_at) VALUES (?, ?, ?)
        ON CONFLICT(chat_id) DO UPDATE SET generation_id = excluded.generation_id, created_at = excluded.created_at
    `);
    const stmtPendingDelete = db.prepare(`DELETE FROM pending_sends WHERE chat_id = ?`);
    const stmtPendingDeleteGeneration = db.prepare(`DELETE FROM pending_sends WHERE chat_id = ? AND generation_id IS ?`);
    const stmtPendingList = db.prepare(`SELECT * FROM pending_sends ORDER BY created_at ASC`);
    // A pending send this old is noise (the one-shot resume window has long
    // passed); swept by the same out-of-band cleanup timer as terminal jobs.
    const stmtPendingExpired = db.prepare(`DELETE FROM pending_sends WHERE created_at < ?`);
    const stmtPendingPruneOverflow = db.prepare(`
        DELETE FROM pending_sends WHERE chat_id IN (
            SELECT chat_id FROM pending_sends ORDER BY created_at DESC LIMIT -1 OFFSET ?
        )
    `);
    const PENDING_SEND_MAX_AGE_MS = 48 * 60 * 60 * 1000;

    // In-memory state for running jobs: abort controller + live byte counter
    // (the DB `bytes` column is only finalized at job end) + a notify list of
    // waiting tail readers. Keyed by job id.
    const activeJobs = new Map();

    // Wake every tail reader waiting on this job (new journal bytes, or the
    // job went terminal). Same-process signaling — no polling on the hot path.
    function notifyJobWaiters(job) {
        const waiters = job.waiters;
        job.waiters = [];
        for (const wake of waiters) wake();
    }

    // Resolves when the job emits (write/terminal) or after a fallback timeout.
    // If the job is already gone (terminal), resolves immediately.
    function waitForJobEvent(jobId, timeoutMs = MODEL_JOB_TAIL_FALLBACK_MS) {
        const job = activeJobs.get(jobId);
        if (!job) return Promise.resolve();
        return new Promise((resolve) => {
            const wake = () => {
                clearTimeout(timer);
                resolve();
            };
            const timer = setTimeout(() => {
                const idx = job.waiters.indexOf(wake);
                if (idx !== -1) job.waiters.splice(idx, 1);
                resolve();
            }, timeoutMs);
            job.waiters.push(wake);
            // The job may have gone terminal between the get() above and the
            // push — its final notify would have missed us, so re-check.
            if (!activeJobs.has(jobId)) notifyJobWaiters(job);
        });
    }

    const resolvedJournalDir = path.resolve(journalDir);
    const journalDirPrefix = resolvedJournalDir.endsWith(path.sep) ? resolvedJournalDir : resolvedJournalDir + path.sep;

    function journalPath(jobId) {
        if (!isSafeIdentifier(jobId, { maxLength: 128 })) {
            throw new Error('Invalid model job id');
        }
        const resolved = resolvePathInsideDir(resolvedJournalDir, `${jobId}.journal`);
        if (!resolved.startsWith(journalDirPrefix)) {
            throw new Error('Model job journal path escapes journal directory');
        }
        return resolved;
    }

    function rowToJson(row, active) {
        return {
            id: row.id,
            chatId: row.chat_id,
            characterId: row.character_id ?? undefined,
            generationId: row.generation_id,
            adapterKind: row.adapter_kind,
            model: row.model ?? undefined,
            modelLabel: row.model_label ?? undefined,
            targetOrigin: row.target_origin ?? undefined,
            kind: row.kind,
            streaming: !!row.streaming,
            decoupledStreaming: !!row.decoupled_streaming,
            escapeOutput: !!row.escape_output,
            status: row.status,
            upstreamStatus: row.upstream_status,
            contentType: row.content_type,
            error: row.error ?? undefined,
            createdAt: row.created_at,
            endedAt: row.ended_at ?? undefined,
            bytes: active ? active.bytesWritten : row.bytes,
            inputTokens: row.input_tokens ?? undefined,
            outputTokens: row.output_tokens ?? undefined,
            maxContext: row.max_context ?? undefined,
            claimed: !!row.claimed
        };
    }

    function getJob(jobId) {
        const row = stmtGet.get(jobId);
        if (!row) return null;
        return rowToJson(row, activeJobs.get(jobId));
    }

    // Only the two recovery views exist — there is no list-all (no client needs
    // it, and it would enumerate every retained job).
    function listJobs(filter) {
        if (filter !== 'active' && filter !== 'unclaimed') {
            return null;
        }
        const rows = filter === 'active' ? stmtListActive.all() : stmtListUnclaimed.all();
        return rows.map((row) => rowToJson(row, activeJobs.get(row.id)));
    }

    function deleteJobFiles(jobId) {
        if (!isSafeIdentifier(jobId, { maxLength: 128 })) return;
        try {
            const targetPath = journalPath(jobId);
            if (!targetPath.startsWith(journalDirPrefix)) return;
            fs.unlinkSync(targetPath);
        } catch { /* already gone */ }
    }

    function cleanupTerminalJobs() {
        const expired = stmtTerminalExpired.all(Date.now() - MODEL_JOB_MAX_RETAINED_AGE_MS);
        const overflow = stmtTerminalOverflow.all(MODEL_JOB_MAX_RETAINED_TERMINAL);
        const ids = new Set([...expired, ...overflow].map((r) => r.id));
        for (const id of ids) {
            stmtDelete.run(id);
            deleteJobFiles(id);
        }
        stmtPendingExpired.run(Date.now() - PENDING_SEND_MAX_AGE_MS);
    }

    // --- pending sends ------------------------------------------------------

    function registerPendingSend(arg) {
        const rawChatId = typeof arg?.chatId === 'string' ? arg.chatId : '';
        if (!rawChatId) return { error: 'chatId is required', httpStatus: 400 };
        const chatId = rawChatId.slice(0, 128);
        const generationId = typeof arg.generationId === 'string' ? arg.generationId.slice(0, 128) : null;
        stmtPendingUpsert.run(chatId, generationId, Date.now());
        stmtPendingPruneOverflow.run(MAX_PENDING_SENDS);
        return { success: true };
    }

    function clearPendingSend(chatId) {
        stmtPendingDelete.run(chatId);
        return { success: true };
    }

    function clearPendingSendGeneration(chatId, generationId) {
        return { cleared: stmtPendingDeleteGeneration.run(chatId, generationId).changes > 0 };
    }

    // Both forms atomically delete and report, so only one claimer wins.
    function claimPendingSend(chatId, generationId) {
        const info = generationId === undefined
            ? stmtPendingDelete.run(chatId)
            : stmtPendingDeleteGeneration.run(chatId, generationId);
        return { claimed: info.changes > 0 };
    }

    function listPendingSends() {
        return stmtPendingList.all().map((row) => ({
            chatId: row.chat_id,
            generationId: row.generation_id,
            createdAt: row.created_at,
        }));
    }

    // Server restart: upstream connections cannot be resumed, so any job that
    // was 'running' when the process died is failed on boot. (Auth headers
    // were memory-only by design, so a restart also loses them — correct.)
    function markRunningJobsFailed(reason = 'server restart') {
        stmtMarkRunningFailed.run(reason, Date.now());
    }

    // Upstream consume loop. Journal writes go through a buffered write stream
    // so upstream reads are not serialized on disk latency; `bytesWritten`
    // counts bytes handed to the stream (readers read the FILE and stop at its
    // real EOF, so the counter is display-only). Status flips to terminal only
    // AFTER end() has fully flushed and closed the file — readers that observe
    // a terminal status at EOF know the file is complete (they still do one
    // more read pass, see stream()).
    async function runJob(job, arg) {
        const ws = fs.createWriteStream(journalPath(job.id), { flags: 'a', mode: 0o600 });
        let writeError = null;
        ws.on('error', (err) => { writeError = writeError || err; });
        const deadlineController = new AbortController();
        let timedOut = false;
        const parsedDeadlineMs = Math.floor(Number(arg.timeoutMs));
        const deadlineMs = (
            Number.isFinite(parsedDeadlineMs)
            && parsedDeadlineMs >= 1
            && parsedDeadlineMs <= MODEL_JOB_MAX_TIMEOUT_MS
        ) ? parsedDeadlineMs : MODEL_JOB_DEFAULT_TIMEOUT_MS;
        const deadlineTimer = setTimeout(() => {
            timedOut = true;
            const timeoutErr = new Error(`Model job timed out after ${deadlineMs}ms`);
            timeoutErr.name = 'TimeoutError';
            deadlineController.abort(timeoutErr);
        }, deadlineMs);
        deadlineTimer.unref?.();
        const combinedSignal = AbortSignal.any([job.controller.signal, deadlineController.signal]);
        let error = null;
        try {
            const upstream = await requestUpstreamStream(arg.targetUrl, {
                method: arg.method,
                headers: arg.headers,
                bodyBuffer: arg.bodyBuffer,
                timeoutMs: deadlineMs,
                signal: combinedSignal,
                allowPrivateOrigins: arg.allowPrivateOrigins,
                excludeLoopbackPorts: arg.excludeLoopbackPorts,
                preValidatedTarget: arg.preValidatedTarget,
                lookup: dnsLookup,
                maxRedirects: 0,
            });
            const contentType = upstream.headers['content-type'] || null;
            stmtSetUpstream.run(upstream.status, contentType, job.id);
            notifyJobWaiters(job);
            for await (const chunk of upstream.body) {
                if (combinedSignal.aborted) break;
                if (!chunk || chunk.length === 0) continue;
                if (writeError) throw writeError;
                if (job.bytesWritten + chunk.length > MODEL_JOB_MAX_JOURNAL_BYTES) {
                    throw new Error(`Model job journal exceeded max size (${MODEL_JOB_MAX_JOURNAL_BYTES} bytes)`);
                }
                const ok = ws.write(chunk);
                job.bytesWritten += chunk.length;
                notifyJobWaiters(job);
                if (!ok) {
                    try {
                        await once(ws, 'drain', { signal: combinedSignal });
                    } catch (drainErr) {
                        if (combinedSignal.aborted) break;
                        throw drainErr;
                    }
                }
            }
            if (writeError) throw writeError;
            if (timedOut) {
                throw new Error(`Model job timed out after ${deadlineMs}ms`);
            }
            if (job.controller.signal.aborted) {
                const abortError = new Error('Model job aborted');
                abortError.name = 'AbortError';
                throw abortError;
            }
        } catch (err) {
            error = err;
        } finally {
            clearTimeout(deadlineTimer);
            // Flush + close before flipping status terminal; resolve even if
            // the stream already errored/destroyed (end() still calls back).
            await new Promise((resolve) => ws.end(resolve));
            if (!error && writeError) error = writeError;
            let status;
            let message = null;
            if (!error) {
                status = 'done';
            } else if (job.controller.signal.aborted) {
                status = 'aborted';
            } else {
                status = 'failed';
                message = timedOut
                    ? `Model job timed out after ${deadlineMs}ms`
                    : String(error?.message || error);
            }
            stmtFinalize.run(status, message, Date.now(), job.bytesWritten, job.id);
            activeJobs.delete(job.id);
            notifyJobWaiters(job);
        }
    }

    // Create a job and fire the upstream request immediately. `arg.headers`
    // (which carry the provider auth) are consumed here and never persisted.
    // Returns { jobId } or throws { httpStatus, message } style errors are
    // left to the route layer — this returns { error, status } instead.
    async function createJob(arg) {
        const rawChatId = typeof arg.chatId === 'string' ? arg.chatId : '';
        if (!rawChatId) {
            return { error: 'chatId is required', httpStatus: 400 };
        }
        const chatId = rawChatId.slice(0, 128);
        const targetUrl = typeof arg.targetUrl === 'string' ? arg.targetUrl.trim() : '';
        // LLM generation requests are always POST with an optional pre-serialized
        // string body (jobFetch stringifies before sending) — reject anything else.
        const method = typeof arg.method === 'string' ? arg.method.toUpperCase() : 'POST';
        if (method !== 'POST') {
            return { error: 'Invalid method', httpStatus: 400 };
        }
        if (arg.body !== undefined && arg.body !== null && typeof arg.body !== 'string') {
            return { error: 'Body must be a string', httpStatus: 400 };
        }
        if (activeJobs.size >= MODEL_JOB_MAX_ACTIVE_JOBS) {
            return { error: 'Too many active model jobs', httpStatus: 429 };
        }
        const allowPrivateOrigins = getAllowedPrivateOrigins ? await getAllowedPrivateOrigins() : null;
        const excludeLoopbackPorts = getExcludedLoopbackPorts ? getExcludedLoopbackPorts() : null;
        let validatedTarget;
        try {
            validatedTarget = await validateOutboundTargetUrl(targetUrl, {
                allowPrivateOrigins,
                excludeLoopbackPorts,
                ...(dnsLookup ? { lookup: dnsLookup } : {}),
            });
        } catch (err) {
            return {
                error: err?.code === 'SSRF_BLOCKED' ? err.message : 'Failed to resolve target URL',
                httpStatus: err?.statusCode || 502,
            };
        }
        const parsedTarget = validatedTarget.url;
        const kind = arg.kind === 'aux' ? 'aux' : 'main';
        const characterId = typeof arg.characterId === 'string' && arg.characterId.trim()
            ? arg.characterId.trim().slice(0, 128)
            : null;
        // Per-chat + optional per-character single-job guard — one active main
        // generation per character (and per chat), enforced server-side at
        // creation time. Main jobs only: aux side requests never collide.
        if (kind === 'main') {
            const running = stmtRunningForChat.get(chatId);
            if (running) {
                // jobId + generationId let the client tell "my own job from a
                // retried send — reattach" apart from a real conflict.
                return { error: 'A job is already running for this chat', reason: 'chat', httpStatus: 409, jobId: running.id, chatId, generationId: running.generation_id };
            }
            if (characterId) {
                const runningForChar = stmtRunningForCharacter.get(characterId);
                if (runningForChar) {
                    return { error: 'A job is already running for this character', reason: 'character', httpStatus: 409, jobId: runningForChar.id, chatId: runningForChar.chat_id, generationId: runningForChar.generation_id };
                }
            }
        }

        let bodyBuffer;
        if (typeof arg.body === 'string') {
            bodyBuffer = Buffer.from(arg.body, 'utf-8');
        }

        const jobId = nodeCrypto.randomUUID();
        const job = {
            id: jobId,
            controller: new AbortController(),
            bytesWritten: 0,
            waiters: []
        };
        stmtInsert.run(
            jobId,
            chatId,
            characterId,
            typeof arg.generationId === 'string' ? arg.generationId.slice(0, 128) : null,
            typeof arg.adapterKind === 'string' ? arg.adapterKind.slice(0, 128) : null,
            typeof arg.model === 'string' ? arg.model.slice(0, 128) : null,
            typeof arg.modelLabel === 'string' ? arg.modelLabel.slice(0, 128) : null,
            parsedTarget.origin + parsedTarget.pathname,
            kind,
            arg.streaming ? 1 : 0,
            arg.decoupledStreaming ? 1 : 0,
            arg.escapeOutput ? 1 : 0,
            Number.isFinite(arg.inputTokens) ? Math.max(0, Math.round(arg.inputTokens)) : null,
            Number.isFinite(arg.outputTokens) ? Math.max(0, Math.round(arg.outputTokens)) : null,
            Number.isFinite(arg.maxContext) ? Math.max(0, Math.round(arg.maxContext)) : null,
            Date.now()
        );
        activeJobs.set(jobId, job);
        // Touch the journal synchronously with 0600 permissions so a stream reader
        // attaching right after the POST returns never races the async open in runJob().
        const jPath = journalPath(jobId);
        fs.closeSync(fs.openSync(jPath, 'w', 0o600));
        enforcePrivateMode(jPath, 0o600);

        const runPromise = runJob(job, {
            targetUrl,
            method,
            headers: normalizeUpstreamHeaders(arg.headers),
            bodyBuffer,
            timeoutMs: normalizeTimeoutMs(Number(arg.timeoutMs)),
            allowPrivateOrigins,
            excludeLoopbackPorts,
            preValidatedTarget: validatedTarget,
        }).catch((err) => {
            // runJob finalizes its own errors; this only guards the guard.
            if (opts.logger) opts.logger.error('[model-jobs] runJob crashed', err);
        });
        return { jobId, runPromise };
    }

    function claimJob(jobId) {
        const row = stmtGet.get(jobId);
        if (!row) return { error: 'Job not found', httpStatus: 404 };
        if (row.status === 'running') return { error: 'Job is still running', httpStatus: 409 };
        stmtClaim.run(jobId);
        return { success: true };
    }

    // Abort if running (the run loop finalizes status to 'aborted'); delete
    // record + journal if already terminal.
    function deleteJob(jobId) {
        if (!isSafeIdentifier(jobId, { maxLength: 128 })) {
            return { error: 'Invalid job id', httpStatus: 400 };
        }
        const row = stmtGet.get(jobId);
        if (!row) return { error: 'Job not found', httpStatus: 404 };
        const active = activeJobs.get(jobId);
        if (active) {
            active.controller.abort();
            return { success: true, aborted: true };
        }
        stmtDelete.run(row.id);
        deleteJobFiles(row.id);
        return { success: true, deleted: true };
    }

    // Journal replay + live tail as one plain HTTP streaming response.
    // Loop: read until EOF → if job terminal, re-stat once and drain any bytes
    // appended between the EOF read and the terminal check → end. If still
    // running, sleep and read again. Race-free because runJob() only flips the
    // status to terminal after its final write, so once we observe terminal
    // the file size is final.
    async function streamJob(jobId, res) {
        if (!isSafeIdentifier(jobId, { maxLength: 128 })) {
            res.status(400).send({ error: 'Invalid job id' });
            return;
        }
        let row = stmtGet.get(jobId);
        if (!row) {
            res.status(404).send({ error: 'Job not found' });
            return;
        }
        let clientGone = false;
        res.on('close', () => { clientGone = true; });
        res.on('error', () => { clientGone = true; });

        // Wait for the upstream response headers before sending ours, so the
        // client can mirror status/content-type — same as a fetch awaiting
        // headers. Bounded: the job goes terminal on upstream failure/timeout.
        while (!clientGone && row && row.status === 'running' && row.upstream_status == null && activeJobs.has(jobId)) {
            await sleep(25);
            row = stmtGet.get(jobId);
        }
        if (clientGone) return;
        if (!row) {
            if (!res.headersSent) res.status(404).send({ error: 'Job not found' });
            return;
        }
        res.status(200);
        res.set('content-type', row.content_type || 'application/octet-stream');
        res.set('x-content-type-options', 'nosniff');
        // no-transform keeps the compression middleware (and any proxy) from
        // buffering/recoding the stream — journal bytes must pass unchanged.
        res.set('cache-control', 'no-cache, no-transform');
        res.set('x-accel-buffering', 'no');
        res.set('x-model-job-id', row.id);
        res.set('x-model-job-status', row.status);
        if (row.upstream_status != null) {
            res.set('x-model-job-upstream-status', String(row.upstream_status));
        }
        res.flushHeaders();

        const filePath = journalPath(row.id);
        if (!filePath.startsWith(journalDirPrefix)) {
            res.end();
            return;
        }
        let fh;
        try {
            fh = await fsp.open(filePath, 'r');
        } catch {
            // Journal may not exist yet (job failed before the upstream
            // connected, or was created microseconds ago) — treat as empty.
            res.end();
            return;
        }
        try {
            let offset = 0;
            let sawTerminal = false;
            while (!clientGone) {
                // Fresh buffer per read: res.write() retains the buffer until
                // the socket flushes it, so a shared scratch buffer would be
                // corrupted by the next read. Not reused → subarray is safe.
                const buf = Buffer.allocUnsafe(64 * 1024);
                const { bytesRead } = await fh.read(buf, 0, buf.length, offset);
                if (bytesRead > 0) {
                    offset += bytesRead;
                    const ok = res.write(buf.subarray(0, bytesRead));
                    if (!ok && !clientGone) {
                        // 'drain' never fires if the client disconnects mid-wait
                        // — clean up every listener on settlement to avoid leaks or unhandled errors.
                        await new Promise((resolve) => {
                            function done() {
                                res.removeListener('drain', done);
                                res.removeListener('close', done);
                                res.removeListener('error', done);
                                resolve();
                            }
                            res.once('drain', done);
                            res.once('close', done);
                            res.once('error', done);
                        });
                    }
                    continue;
                }
                if (sawTerminal) break;
                if (!activeJobs.has(jobId)) {
                    // Terminal — one more read pass catches bytes appended
                    // between our EOF read and this status check.
                    sawTerminal = true;
                    continue;
                }
                // Wait for the writer's notify (journal bytes or terminal);
                // the fallback timeout is only a safety net.
                await waitForJobEvent(jobId);
            }
        } finally {
            await fh.close();
        }
        if (!clientGone && !res.writableEnded) res.end();
    }

    const modelJobWsServer = new WebSocketServer({ noServer: true, maxPayload: 64 * 1024 });
    const WS_MAX_BUFFERED_BYTES = 512 * 1024;

    // WebSocket journal replay + live tail. Uses the browser/WebView's
    // WebSocket pool instead of the 6-connection HTTP/1.1 pool so multiple
    // characters can stream concurrently without starving /api/patch or cancel.
    // Supports `?offset=N` on reconnect so resumed sockets skip already-read bytes.
    async function streamJobWs(jobId, ws, { startOffset = 0 } = {}) {
        let row = stmtGet.get(jobId);
        if (!row) {
            if (ws.readyState === 1) {
                ws.send(JSON.stringify({ type: 'end', status: 'failed', error: 'Job not found' }));
                ws.close(1008, 'Job not found');
            }
            return;
        }
        let clientGone = false;
        let isAlive = true;
        const onGone = () => { clientGone = true; };
        ws.on('close', onGone);
        ws.on('error', onGone);
        ws.on('pong', () => { isAlive = true; });
        const heartbeatTimer = setInterval(() => {
            if (clientGone || ws.readyState !== 1) return;
            if (!isAlive) {
                clientGone = true;
                try { ws.terminate(); } catch {}
                return;
            }
            isAlive = false;
            try {
                ws.ping();
                ws.send(JSON.stringify({ type: 'ping', ts: Date.now() }));
            } catch {}
        }, wsHeartbeatMs);
        heartbeatTimer.unref?.();

        try {
            while (!clientGone && ws.readyState === 1 && row && row.status === 'running' && row.upstream_status == null && activeJobs.has(jobId)) {
                await waitForJobEvent(jobId, 25);
                row = stmtGet.get(jobId);
            }
            if (clientGone || ws.readyState !== 1) return;
            if (!row) {
                ws.send(JSON.stringify({ type: 'end', status: 'failed', error: 'Job not found' }));
                ws.close(1008, 'Job not found');
                return;
            }

            ws.send(JSON.stringify({
                type: 'headers',
                jobId: row.id,
                status: row.status,
                upstreamStatus: row.upstream_status,
                contentType: row.content_type || 'application/octet-stream',
            }));

            const filePath = journalPath(jobId);
            let fh = null;
            try {
                fh = await fsp.open(filePath, 'r');
            } catch {
                fh = null;
            }

            if (fh) {
                try {
                    let offset = Number.isFinite(startOffset) && startOffset > 0
                        ? Math.min(Math.floor(startOffset), MODEL_JOB_MAX_JOURNAL_BYTES)
                        : 0;
                    let sawTerminal = false;
                    while (!clientGone && ws.readyState === 1) {
                        if (ws.bufferedAmount > WS_MAX_BUFFERED_BYTES) {
                            await sleep(25);
                            continue;
                        }
                        const buf = Buffer.allocUnsafe(64 * 1024);
                        const { bytesRead } = await fh.read(buf, 0, buf.length, offset);
                        if (bytesRead > 0) {
                            offset += bytesRead;
                            if (clientGone || ws.readyState !== 1) break;
                            ws.send(buf.subarray(0, bytesRead), { binary: true }, (err) => {
                                if (err) clientGone = true;
                            });
                            continue;
                        }
                        if (sawTerminal) break;
                        if (!activeJobs.has(jobId)) {
                            sawTerminal = true;
                            continue;
                        }
                        await waitForJobEvent(jobId);
                    }
                } finally {
                    await fh.close();
                }
            }

            if (clientGone || ws.readyState !== 1) return;
            const finalRow = stmtGet.get(jobId);
            ws.send(JSON.stringify({
                type: 'end',
                status: finalRow?.status ?? 'done',
                error: finalRow?.error ?? undefined,
            }), (err) => {
                if (err) clientGone = true;
            });
            ws.close(1000, 'done');
        } finally {
            clearInterval(heartbeatTimer);
        }
    }

    async function handleWebSocketUpgrade(req, socket, head, { isAuthorized, isAllowedWsOrigin }) {
        let reqUrl;
        try {
            reqUrl = new URL(req.url || '/', 'http://localhost');
        } catch {
            socket.write('HTTP/1.1 400 Bad Request\r\n\r\n');
            socket.destroy();
            return true;
        }
        const match = reqUrl.pathname.match(/^\/api\/model-jobs\/([^/]+)\/ws$/);
        if (!match) return false;

        if (typeof isAllowedWsOrigin === 'function' && !isAllowedWsOrigin(req)) {
            socket.write('HTTP/1.1 403 Forbidden\r\n\r\n');
            socket.destroy();
            return true;
        }

        const rawHeaderAuth = req.headers['risu-auth'];
        const auth = reqUrl.searchParams.get('risu-auth')
            || (typeof rawHeaderAuth === 'string' ? rawHeaderAuth : Array.isArray(rawHeaderAuth) ? rawHeaderAuth[0] : '');
        if (!await isAuthorized({ headers: { 'risu-auth': auth } })) {
            socket.write('HTTP/1.1 401 Unauthorized\r\n\r\n');
            socket.destroy();
            return true;
        }

        let jobId;
        try {
            jobId = decodeURIComponent(match[1]);
        } catch {
            socket.write('HTTP/1.1 400 Bad Request\r\n\r\n');
            socket.destroy();
            return true;
        }
        if (!isSafeIdentifier(jobId, { maxLength: 128 })) {
            socket.write('HTTP/1.1 400 Bad Request\r\n\r\n');
            socket.destroy();
            return true;
        }
        if (!stmtGet.get(jobId)) {
            socket.write('HTTP/1.1 404 Not Found\r\n\r\n');
            socket.destroy();
            return true;
        }

        const rawOffset = Number(reqUrl.searchParams.get('offset') ?? '0');
        const startOffset = Number.isFinite(rawOffset) && rawOffset > 0
            ? Math.min(Math.floor(rawOffset), MODEL_JOB_MAX_JOURNAL_BYTES)
            : 0;

        modelJobWsServer.handleUpgrade(req, socket, head, (ws) => {
            void streamJobWs(jobId, ws, { startOffset }).catch((err) => {
                if (opts.logger) opts.logger.error('[model-jobs] WS stream failed', err);
                try { ws.close(1011, 'stream error'); } catch {}
            });
        });
        return true;
    }

    // Express wiring. `auth(req, res)` must behave like server.cjs
    // checkProxyAuth: send its own error response and return false on failure.
    function registerRoutes(app, { auth, checkSession, wsEnabled = false }) {
        const asyncHandler = (fn) => (req, res, next) => Promise.resolve(fn(req, res, next)).catch(next);
        const modelJobLimiter = rateLimit({
            windowMs: 60_000,
            max: 600,
            standardHeaders: true,
            legacyHeaders: false,
            validate: { xForwardedForHeader: false },
            message: { error: 'Too many requests. Please try again later.' },
        });

        app.post('/api/model-jobs', modelJobLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const result = await createJob({
                targetUrl: req.body?.targetUrl,
                method: req.body?.method,
                headers: req.body?.headers,
                body: req.body?.body,
                chatId: req.body?.chatId,
                characterId: req.body?.characterId,
                generationId: req.body?.generationId,
                adapterKind: req.body?.adapterKind,
                model: req.body?.model,
                modelLabel: req.body?.modelLabel,
                inputTokens: req.body?.inputTokens,
                outputTokens: req.body?.outputTokens,
                maxContext: req.body?.maxContext,
                kind: req.body?.kind,
                streaming: !!req.body?.streaming,
                decoupledStreaming: !!req.body?.decoupledStreaming,
                escapeOutput: !!req.body?.escapeOutput,
                timeoutMs: req.body?.timeoutMs
            });
            if (result.error) {
                const payload = {
                    error: result.error,
                    reason: result.reason,
                    jobId: result.jobId,
                    chatId: result.chatId,
                    generationId: result.generationId,
                };
                if (wsEnabled && result.httpStatus === 409) {
                    payload.wsStream = true;
                }
                res.status(result.httpStatus).send(payload);
                return;
            }
            res.send(wsEnabled ? { jobId: result.jobId, wsStream: true } : { jobId: result.jobId });
        }));

        app.get('/api/model-jobs', modelJobLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const filter = req.query.active ? 'active' : req.query.unclaimed ? 'unclaimed' : null;
            const jobs = listJobs(filter);
            if (!jobs) {
                res.status(400).send({ error: 'active=1 or unclaimed=1 filter is required' });
                return;
            }
            res.send({ jobs });
        }));

        app.get('/api/model-jobs/:id/stream', modelJobLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            if (!isSafeIdentifier(req.params.id, { maxLength: 128 })) {
                res.status(400).send({ error: 'Invalid job id' });
                return;
            }
            await streamJob(req.params.id, res);
        }));

        app.get('/api/model-jobs/:id', modelJobLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            if (!isSafeIdentifier(req.params.id, { maxLength: 128 })) {
                res.status(400).send({ error: 'Invalid job id' });
                return;
            }
            const job = getJob(req.params.id);
            if (!job) {
                res.status(404).send({ error: 'Job not found' });
                return;
            }
            res.send(job);
        }));

        app.post('/api/model-jobs/:id/claim', modelJobLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            if (typeof checkSession === 'function' && !checkSession(req, res)) return;
            if (!isSafeIdentifier(req.params.id, { maxLength: 128 })) {
                res.status(400).send({ error: 'Invalid job id' });
                return;
            }
            const result = claimJob(req.params.id);
            if (result.error) {
                res.status(result.httpStatus).send({ error: result.error });
                return;
            }
            res.send(result);
        }));

        app.delete('/api/model-jobs/:id', modelJobLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            if (!isSafeIdentifier(req.params.id, { maxLength: 128 })) {
                res.status(400).send({ error: 'Invalid job id' });
                return;
            }
            const result = deleteJob(req.params.id);
            if (result.error) {
                res.status(result.httpStatus).send({ error: result.error });
                return;
            }
            res.send(result);
        }));

        const pendingSendLimiter = rateLimit({
            windowMs: 30_000,
            max: 30,
            skipSuccessfulRequests: true,
            standardHeaders: true,
            legacyHeaders: false,
            validate: { xForwardedForHeader: false },
            message: { error: 'Too many failed requests. Please try again later.' },
        });
        const pendingSendJson = express.json({ limit: '64kb' });
        app.post('/api/pending-sends', pendingSendLimiter, pendingSendJson, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const result = registerPendingSend({
                chatId: req.body?.chatId,
                generationId: req.body?.generationId,
            });
            if (result.error) {
                res.status(result.httpStatus).send({ error: result.error });
                return;
            }
            res.send(result);
        }));

        app.get('/api/pending-sends', pendingSendLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            res.send({ pendingSends: listPendingSends() });
        }));

        app.delete('/api/pending-sends/:chatId', pendingSendLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            res.send(clearPendingSend(req.params.chatId));
        }));

        app.delete('/api/pending-sends/:chatId/generations', pendingSendLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            if (req.body?.generationId !== null && typeof req.body?.generationId !== 'string') {
                return res.status(400).send({ error: 'generationId is required' });
            }
            res.send(clearPendingSendGeneration(req.params.chatId, req.body.generationId));
        }));

        app.post('/api/pending-sends/:chatId/generations/claim', pendingSendLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            if (req.body?.generationId !== null && typeof req.body?.generationId !== 'string') {
                return res.status(400).send({ error: 'generationId is required' });
            }
            res.send(claimPendingSend(req.params.chatId, req.body.generationId));
        }));

        app.post('/api/pending-sends/:chatId/claim', pendingSendLimiter, asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            res.send(claimPendingSend(req.params.chatId));
        }));
    }

    // Boot: fail any jobs left 'running' by a previous process.
    markRunningJobsFailed();

    // Rotation runs out-of-band (boot + a modest interval) rather than on the
    // createJob hot path — the two full-scan queries don't belong per-insert.
    cleanupTerminalJobs();
    const cleanupTimer = setInterval(cleanupTerminalJobs, MODEL_JOB_CLEANUP_INTERVAL_MS);
    cleanupTimer.unref();

    return {
        registerRoutes,
        createJob,
        getJob,
        listJobs,
        claimJob,
        deleteJob,
        streamJob,
        streamJobWs,
        handleWebSocketUpgrade,
        registerPendingSend,
        clearPendingSend,
        claimPendingSend,
        listPendingSends,
        markRunningJobsFailed,
        cleanupTerminalJobs,
        journalPath,
        close: () => {
            clearInterval(cleanupTimer);
            try { db.pragma('wal_checkpoint(TRUNCATE)'); } catch {}
            try { db.close(); } catch {}
        }
    };
}

module.exports = { createModelJobs, normalizeUpstreamHeaders, requestUpstreamStream };
