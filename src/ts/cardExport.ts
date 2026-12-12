export type CardImageFormat = 'png' | 'charx' | 'charxJpeg'

const formats = {
    png: ['Image File', 'png'],
    charx: ['CharX File', 'charx'],
    charxJpeg: ['CharX Embeded Jpeg', 'jpeg'],
} as const

/** The suggested download name only. Never alter the name inside the card. */
export function cardDownloadName(name: string, type: CardImageFormat) {
    const [fallback, extension] = formats[type]
    const cleaned = (name ?? '').replace(/[<>:"/\\|?*.,\x00-\x1f\x7f]/g, '').trim()
    // Leave room for the extension on filesystems with a 255-byte limit.
    let base = ''
    const encoder = new TextEncoder()
    let bytes = 0
    for (const ch of cleaned) {
        bytes += encoder.encode(ch).length
        if (bytes > 240) break
        base += ch
    }
    base = base.trimEnd() || fallback
    if (/^(con|prn|aux|nul|com[1-9]|lpt[1-9])$/i.test(base)) base = '_' + base
    return { base, extension }
}
