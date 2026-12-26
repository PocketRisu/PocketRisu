import type { ResolvedModelProfileSnapshot } from 'src/ts/preset/types'

export interface BodyInterceptor {
    id: string
    callback: (body: any, type: string) => Promise<any>
    nativeBody?: 'json' | 'text'
}

type Body = Record<string, unknown>

function readObject(text: string): Body | undefined {
    try {
        const parsed = JSON.parse(text)
        if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) return parsed
    } catch { /* not a JSON object */ }
}

// The adapter and job metadata have already agreed on the wire model,
// response decoder, tool gate and cache resource. Do not let a body hook
// switch any of those after the fact.
const presetControls = new Set([
    'model', 'stream', 'stream_options', 'tools', 'tool_choice', 'parallel_tool_calls',
    'functions', 'function_call', 'toolConfig', 'tool_config', 'cachedContent', 'cached_content',
])
const credentialKey = /^(?:api[-_]?key|x-(?:goog-)?api-key|authorization|access[-_]?token|serviceAccountJson|private_key)$/i

// Every callback gets a fresh object or the last accepted wire string. A
// throwing callback may already have had side effects, so never invoke it
// again with a different type.
export async function interceptBody(
    body: string, tag: string, hooks: readonly BodyInterceptor[],
    signal?: AbortSignal | null, profile?: ResolvedModelProfileSnapshot,
): Promise<string> {
    const hidden = new Set<string>()
    if (profile) {
        for (const field of profile.schema) {
            if (field.secret && field.mapsTo?.target === 'body') hidden.add(field.mapsTo.path.split('.')[0])
        }
    }
    for (const hook of [...hooks]) {
        signal?.throwIfAborted()
        try {
            if (!profile && hook.nativeBody !== 'json') {
                const replacement = await hook.callback(body, tag)
                if (typeof replacement === 'string') body = replacement || body
                else if (replacement && typeof replacement === 'object' && !Array.isArray(replacement)) {
                    const encoded = JSON.stringify(replacement)
                    if (readObject(encoded)) body = encoded
                }
                continue
            }
            const original = readObject(body)
            if (!original) continue
            const input = JSON.parse(body)
            for (const key of Object.keys(input)) {
                if (hidden.has(key) || credentialKey.test(key)) delete input[key]
            }
            const replacement = await hook.callback(input, tag)
            if (!replacement) continue
            const edited = readObject(typeof replacement === 'string' ? replacement : JSON.stringify(replacement))
            if (!edited) continue
            for (const key of new Set([...Object.keys(original), ...Object.keys(edited)])) {
                if (!hidden.has(key) && !credentialKey.test(key) && !(profile && presetControls.has(key))) continue
                if (Object.hasOwn(original, key)) edited[key] = original[key]
                else delete edited[key]
            }
            body = JSON.stringify(edited)
        } catch {
            console.warn('[BodyInterceptor] Ignoring failed callback for', tag)
        }
    }
    signal?.throwIfAborted()
    return body
}

// Wrap the logger, so both a job and its possible direct fallback use the
// same edited body. Token exchange and cache maintenance use separate fetches.
export function withPresetInterceptors(
    send: typeof fetch, profile: ResolvedModelProfileSnapshot, hooks: readonly BodyInterceptor[],
): typeof fetch {
    return (async (input: RequestInfo | URL, init?: RequestInit) => {
        if (!hooks.length || init?.method !== 'POST' || typeof init.body !== 'string') return send(input, init)
        const body = await interceptBody(init.body, 'preset_' + profile.adapterKind, hooks, init.signal, profile)
        return send(input, { ...init, body })
    }) as typeof fetch
}
