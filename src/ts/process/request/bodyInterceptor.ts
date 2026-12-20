import { bodyIntercepterStore } from 'src/ts/stores.svelte'

const DANGEROUS_KEYS = new Set(['__proto__', 'constructor', 'prototype'])

function stripDangerousKeys(value: unknown): unknown {
    if (value === null || typeof value !== 'object') return value
    if (Array.isArray(value)) return value.map(stripDangerousKeys)
    const out: Record<string, unknown> = {}
    for (const key of Object.keys(value)) {
        if (DANGEROUS_KEYS.has(key)) continue
        out[key] = stripDangerousKeys((value as Record<string, unknown>)[key])
    }
    return out
}
function cloneForInterceptor<T>(value: T): T {
    if (value === null || typeof value !== 'object') return value
    try {
        return structuredClone(value)
    } catch {
        try {
            return JSON.parse(JSON.stringify(value))
        } catch {
            return value
        }
    }
}

function isJsonObjectOrArray(value: unknown): value is Record<string, unknown> | unknown[] {
    return typeof value === 'object' && value !== null
}

function parseJsonObjectOrArray(raw: string): Record<string, unknown> | unknown[] | null {
    try {
        const parsed = JSON.parse(raw)
        if (!isJsonObjectOrArray(parsed)) return null
        return stripDangerousKeys(parsed) as Record<string, unknown> | unknown[]
    } catch {
        return null
    }
}

function hasBodyInterceptors(): boolean {
    if (!bodyIntercepterStore) return false
    if (Array.isArray(bodyIntercepterStore)) return bodyIntercepterStore.length > 0
    if (typeof (bodyIntercepterStore as { size?: unknown }).size === 'number') {
        return ((bodyIntercepterStore as { size: number }).size) > 0
    }
    return false
}

function nextJsonBody(draft: unknown, result: unknown): unknown {
    if (result === undefined || result === null) return draft
    if (isJsonObjectOrArray(result)) return stripDangerousKeys(result)
    if (typeof result === 'string') {
        const reparsed = parseJsonObjectOrArray(result)
        return reparsed ?? draft
    }
    // Ignore falsy/primitive returns ('', false, 0, etc.) so they cannot corrupt JSON payloads.
    return draft
}
/**
 * Runs registered V3 body interceptors against an object request body
 * (`globalFetch` path). Each callback receives a draft clone so a throwing
 * interceptor never partially corrupts the body and is never invoked twice.
 */
export async function applyBodyInterceptorsToObject<T>(body: T, tag: string): Promise<T> {
    if (!tag || !hasBodyInterceptors()) {
        return body
    }
    let current: unknown = body
    for (const interceptor of bodyIntercepterStore) {
        const draft = cloneForInterceptor(current)
        try {
            const result = await interceptor.callback(draft, tag)
            current = isJsonObjectOrArray(current)
                ? nextJsonBody(draft, result)
                : (result !== undefined && result !== null ? result : draft)
        } catch (err) {
            console.error(err)
        }
    }
    return current as T
}

/**
 * Runs registered V3 body interceptors against a serialized string request body
 * (`fetchNative` and model-preset transports). JSON object/array payloads are
 * parsed once so callbacks receive the documented JS object (matching
 * `globalFetch` and `risuai.d.ts`), and re-serialized after the chain finishes.
 *
 * Each interceptor is invoked at most once — errors are caught and logged
 * without retrying with a different type so plugin side effects never duplicate.
 */
export async function applyBodyInterceptorsToString(body: string, tag: string): Promise<string> {
    if (!tag || !hasBodyInterceptors()) {
        return body
    }

    const parsedInitial = parseJsonObjectOrArray(body)
    if (parsedInitial === null) {
        let current = body
        for (const interceptor of bodyIntercepterStore) {
            try {
                const result = await interceptor.callback(current, tag)
                if (typeof result === 'string' && result.length > 0) {
                    current = result
                } else if (isJsonObjectOrArray(result)) {
                    current = JSON.stringify(result)
                }
            } catch (err) {
                console.error(err)
            }
        }
        return current
    }

    let current: unknown = parsedInitial
    let ranAny = false
    for (const interceptor of bodyIntercepterStore) {
        const draft = cloneForInterceptor(current)
        try {
            const result = await interceptor.callback(draft, tag)
            current = nextJsonBody(draft, result)
            ranAny = true
        } catch (err) {
            console.error(err)
        }
    }

    if (!ranAny) return body
    if (typeof current === 'string') return current
    return JSON.stringify(current)
}

function isExternalProviderUrl(input: RequestInfo | URL): boolean {
    const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
    let parsed: URL
    try {
        parsed = new URL(url)
    } catch {
        return false
    }
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return false
    // Absolute same-origin internal URLs are skipped
    const sameOrigin = globalThis.location?.origin
    if (sameOrigin && parsed.origin === sameOrigin) {
        const path = parsed.pathname
        if (
            path === '/api' ||
            path.startsWith('/api/') ||
            path.startsWith('/proxy') ||
            path.startsWith('/hub-proxy') ||
            path.startsWith('/proxy-stream-jobs')
        ) {
            return false
        }
    }
    return true
}

/**
 * Wraps a model-preset transport fetch so registered body interceptors run
 * exactly once per outbound provider request — before request logging and
 * before server job creation (and without re-running on job→proxy fallback).
 * Relative and same-origin `/api/*` paths (e.g. token endpoints) are never intercepted.
 */
export function wrapPresetBodyInterceptor(fetchImpl: typeof fetch, adapterKind: string): typeof fetch {
    const tag = `preset_${adapterKind}`
    return (async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
        if (typeof init?.body === 'string' && isExternalProviderUrl(input)) {
            const interceptedBody = await applyBodyInterceptorsToString(init.body, tag)
            if (interceptedBody !== init.body) {
                return fetchImpl(input, { ...init, body: interceptedBody })
            }
        }
        return fetchImpl(input, init)
    }) as typeof fetch
}
