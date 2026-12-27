// RisuSave type 12 cannot be represented by legacy MessagePack. Only saves
// with these namespaces need the block format. Keep the original KV frames
// (including their compression, JSON spelling and any future fields) intact.
const encoder = new TextEncoder()
const magic = encoder.encode('RISUSAVE\0')

export function frameBlock(type, name, payload, compressed = false) {
    const key = encoder.encode(name)
    if (key.length > 255 || payload.length > 0xffffffff) throw new Error('RisuSave block too large')
    const frame = new Uint8Array(7 + key.length + payload.length)
    frame.set([type, Number(compressed), key.length])
    frame.set(key, 3)
    new DataView(frame.buffer).setUint32(3 + key.length, payload.length, true)
    frame.set(payload, 7 + key.length)
    return frame
}

// Shared by the server and the client-side partial backup writer. One
// character per block avoids stringifying an entire large chat library.
export function encodeWithSaveKV(database, kvFrames, gzip = null) {
    const parts = [magic]
    function add(type, name, value) {
        const bytes = encoder.encode(JSON.stringify(value))
        parts.push(frameBlock(type, name, gzip ? gzip(bytes) : bytes, !!gzip))
    }
    const { characters = [], ...root } = database
    add(1, 'root', { ...root, characters: [] })
    for (const [index, character] of characters.entries()) {
        add(2, 'char-' + index, character)
    }
    for (const frame of kvFrames) parts.push(frame)
    const result = new Uint8Array(parts.reduce((n, part) => n + part.length, 0))
    let offset = 0
    for (const part of parts) {
        result.set(part, offset)
        offset += part.length
    }
    return result
}
