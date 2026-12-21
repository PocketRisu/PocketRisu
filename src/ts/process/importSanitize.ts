import * as fflate from 'fflate'

export const DANGEROUS_OBJECT_KEYS = new Set(['__proto__', 'constructor', 'prototype'])

export function isDangerousObjectKey(key: string): boolean {
    return DANGEROUS_OBJECT_KEYS.has(key)
}

/**
 * Parses JSON while dropping prototype-pollution keys (`__proto__`,
 * `constructor`, `prototype`) at every nesting level.
 */
export function safeJsonParse<T = any>(text: string): T {
    return JSON.parse(text, (key, value) => (DANGEROUS_OBJECT_KEYS.has(key) ? undefined : value))
}

/**
 * Recursively deletes own `__proto__`, `constructor`, and `prototype` keys
 * from plain objects decoded by MsgPack or other deserializers.
 */
export function stripDangerousKeys<T>(value: T): T {
    const seen = new WeakSet<object>()
    const visit = (node: unknown): void => {
        if (!node || typeof node !== 'object') return
        if (ArrayBuffer.isView(node) || node instanceof ArrayBuffer) return
        if (seen.has(node)) return
        seen.add(node)
        if (Array.isArray(node)) {
            for (const item of node) visit(item)
            return
        }
        const record = node as Record<string, unknown>
        for (const key of Object.keys(record)) {
            if (DANGEROUS_OBJECT_KEYS.has(key)) {
                delete record[key]
                continue
            }
            visit(record[key])
        }
    }
    visit(value)
    return value
}

/**
 * Streaming inflate (auto-detects gzip/zlib/raw-deflate) that aborts as soon as
 * expanded output exceeds `maxBytes`, preventing decompression-bomb OOMs.
 */
export function boundedDecompress(data: Uint8Array, maxBytes: number): Uint8Array {
    if (maxBytes <= 0) {
        throw new Error('Invalid decompression limit')
    }
    const chunks: Uint8Array[] = []
    let total = 0
    const decompressor = new fflate.Decompress((chunk) => {
        total += chunk.byteLength
        if (total > maxBytes) {
            throw new Error(`Decompressed payload exceeds size limit (${maxBytes} bytes)`)
        }
        chunks.push(chunk)
    })
    const FEED_CHUNK = 16 * 1024
    for (let offset = 0; offset < data.byteLength; offset += FEED_CHUNK) {
        const end = Math.min(offset + FEED_CHUNK, data.byteLength)
        decompressor.push(data.subarray(offset, end), end === data.byteLength)
    }
    if (data.byteLength === 0) {
        decompressor.push(new Uint8Array(0), true)
    }
    const out = new Uint8Array(total)
    let pos = 0
    for (const part of chunks) {
        out.set(part, pos)
        pos += part.byteLength
    }
    return out
}

/**
 * Reads a Web `ReadableStream<Uint8Array>` up to `maxBytes`, cancelling the
 * stream immediately if the expanded payload exceeds the ceiling.
 */
export async function readBoundedStream(
    stream: ReadableStream<Uint8Array>,
    maxBytes: number,
): Promise<Uint8Array> {
    const reader = stream.getReader()
    const chunks: Uint8Array[] = []
    let total = 0
    try {
        while (true) {
            const { done, value } = await reader.read()
            if (done) break
            if (!value || value.byteLength === 0) continue
            total += value.byteLength
            if (total > maxBytes) {
                await reader.cancel().catch(() => {})
                throw new Error(`Decompressed stream exceeds size limit (${maxBytes} bytes)`)
            }
            chunks.push(value)
        }
    } finally {
        reader.releaseLock()
    }
    const out = new Uint8Array(total)
    let pos = 0
    for (const part of chunks) {
        out.set(part, pos)
        pos += part.byteLength
    }
    return out
}

/**
 * Validates that a RisuSave remote block name is a single safe identifier
 * without path separators, traversal sequences, or NUL bytes.
 */
export function isSafeRemoteBlockName(name: unknown): name is string {
    return (
        typeof name === 'string' &&
        name.length > 0 &&
        name.length <= 255 &&
        !name.includes('..') &&
        !name.includes('/') &&
        !name.includes('\\') &&
        !name.includes('\0')
    )
}
