const OPEN = '<Thoughts>'
const CLOSE = '</Thoughts>'

// Record pairs once. Repeatedly scanning the remaining text for the
// opposite tag can take quadratic time on long, malformed model output.
function closingTags(data: string): Map<number, number> {
    const closes = new Map<number, number>()
    const stack: number[] = []
    for (const tag of data.matchAll(/<\/?Thoughts>/g)) {
        if (tag[0] === OPEN) stack.push(tag.index)
        else if (stack.length) closes.set(stack.pop()!, tag.index)
    }
    return closes
}

export function replaceThoughtBlocks(data: string, replacer: (content: string) => string, opts: { stripTrailingNewlines?: boolean } = {}): string {
    if (!data.includes(OPEN)) return data
    const closes = closingTags(data)
    let out = ''
    let cursor = 0
    while (true) {
        const openIdx = data.indexOf(OPEN, cursor)
        if (openIdx === -1) {
            out += data.substring(cursor)
            break
        }
        const start = openIdx + OPEN.length
        // An unmatched opener can be a literal mention inside a block.
        const close = closes.get(openIdx) ?? data.indexOf(CLOSE, start)
        if (close === -1) {
            out += data.substring(cursor)
            break
        }
        let end = close + CLOSE.length
        if (opts.stripTrailingNewlines) {
            while (end < data.length && data.charCodeAt(end) === 10) end++
        }
        out += data.substring(cursor, openIdx) + replacer(data.substring(start, close))
        cursor = end
    }
    return out
}
