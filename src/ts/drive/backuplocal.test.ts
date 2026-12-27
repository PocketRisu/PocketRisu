import { expect, test, vi } from 'vitest'
import { frameBlock } from '../../../server/node/saveKv.mjs'
import { SavePartialLocalBackup } from './backuplocal'

const { read, write, fail, kv, abort } = vi.hoisted(() => ({
    read: vi.fn(async () => new Uint8Array([1, 2, 3])),
    write: vi.fn(),
    fail: vi.fn(),
    kv: vi.fn(async () => new Response(null, { status: 204 })),
    abort: vi.fn(),
}))

vi.mock('../globalApi.svelte', () => ({
    forageStorage: { getItem: read, authFetch: kv },
    LocalWriter: class {
        async init() { return true }
        writeBackup = write
        writer = { abort }
        async close() {}
    },
}))
vi.mock('../alert', () => ({
    alertConfirm: async () => true, alertWait: vi.fn(), alertError: fail, notifySuccess: vi.fn(),
}))
vi.mock('src/lang', () => ({ language: {} }))
vi.mock('../characterArchive', () => ({ fetchArchivedCharactersInline: async () => [] }))
vi.mock('../storage/chatStorage', () => ({}))
vi.mock('../plugins/pluginStorageStore', () => ({ snapshotAll: async () => ({}) }))
vi.mock('../storage/risuSave', () => ({ encodeRisuSaveLegacy: () => new Uint8Array([4]) }))
vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => ({
        characters: [{ image: 'assets/main.webp', chats: [], additionalAssets: [['sound', 'assets/song.mp3']] }],
        userIcon: 'assets/user.png',
        personas: [{ icon: 'assets/avatar.jpg' }, { icon: 'assets/main.webp' }],
        customBackground: 'other/not-an-asset.png',
    }),
}))

test('partial backups include selected assets of any format exactly once and skip unrelated keys', async () => {
    await SavePartialLocalBackup()
    expect(fail).not.toHaveBeenCalled()
    expect(write.mock.calls.at(-1)?.[1]).toEqual(new Uint8Array([4]))
    const selected = ['assets/main.webp', 'assets/user.png', 'assets/avatar.jpg']
    expect(read.mock.calls).toEqual(selected.map(key => [key]))
    expect(write.mock.calls.map(([name]) => name)).toEqual([...selected, 'database.risudat'])
})

test('partial backups include opaque upstream namespaces verbatim', async () => {
    write.mockClear()
    const frame = frameBlock(12, 'kv:example', new TextEncoder().encode('{"version":1,"entries":[]}'))
    kv.mockResolvedValueOnce(new Response(frame, { headers: { 'content-type': 'application/octet-stream', 'x-save-kv-bytes': String(frame.length) } }))
    await SavePartialLocalBackup()
    expect(kv).toHaveBeenCalledWith('/api/backup/export/save-kv', { cache: 'no-store' })
    const db = write.mock.calls.at(-1)?.[1] as Uint8Array
    expect(new TextDecoder().decode(db.slice(0, 9))).toBe('RISUSAVE\0')
    expect(db.slice(-frame.length)).toEqual(frame)
})

const valid = frameBlock(12, 'kv:a', new TextEncoder().encode('{"version":1,"entries":[]}'))
const binary = { 'content-type': 'application/octet-stream', 'x-save-kv-bytes': String(valid.length) }

test.each([
    ['stale session', new Response(null, { status: 423 })],
    ['HTML fallback', new Response('<html>')],
    ['missing bytes', new Response(new Uint8Array(), { headers: binary })],
    ['truncated frame', new Response(valid.slice(0, -1), { headers: binary })],
    ['lost second frame', new Response(valid, { headers: { ...binary, 'x-save-kv-bytes': String(valid.length * 2) } })],
] as const)('aborts a partial backup before writing a database on %s', async (_, response) => {
    write.mockClear()
    fail.mockClear()
    abort.mockClear()
    kv.mockResolvedValueOnce(response)
    await SavePartialLocalBackup()
    expect(abort).toHaveBeenCalledOnce()
    expect(fail).toHaveBeenCalledWith(expect.stringContaining('SaveKV'))
    expect(write.mock.calls.some(([name]) => name === 'database.risudat')).toBe(false)
})
