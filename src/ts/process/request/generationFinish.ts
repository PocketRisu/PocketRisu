// Providers can send a final metadata-only frame after the visible answer.
export function firstReplyText(chunk: Record<string, string>): string | undefined {
    const key = Object.keys(chunk).find(key => !key.startsWith('__'))
    return key === undefined ? undefined : chunk[key]
}

export function generationFinish(reason?: string) {
    if (!reason) return {}
    return {
        stopReason: reason,
        truncated: reason === 'length' || reason === 'max_tokens' || reason === 'MAX_TOKENS',
    }
}
