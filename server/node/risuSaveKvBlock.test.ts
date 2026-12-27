import { describe, expect, it } from 'vitest'
import { createRequire } from 'node:module'
import { block } from '../../test/compat/helpers/fakeRisuAccount'

const require = createRequire(import.meta.url)
const utils = require('./utils.cjs') as typeof import('./utils.cjs')

const MAGIC_RISUSAVE = Buffer.from('RISUSAVE\0', 'latin1')

describe('RisuSave KV block (upstream SaveKV)', () => {
    it('reserves block type 12', () => {
        expect(utils.RisuSaveType.KV).toBe(12)
    })

    it('retains original namespace bytes outside the DB and keeps other blocks intact', async () => {
        const first = block(12, 'kv:example', { version: 1, entries: [] })
        const last = block(12, 'kv:example', '{"version":2, "entries":[{"k":"1","v":9007199254740993}],"future":true}')
        const special = block(12, 'kv:__proto__', { version: 1, entries: [{ k: 'constructor', v: 0 }] })
        const save = Buffer.concat([
            MAGIC_RISUSAVE, block(1, 'root', { username: 'kept' }), first, special, last,
            block(2, 'char-1', { chaId: 'char-1', name: 'Alice', chats: [] }),
        ])
        const saveKV = new Map<string, Buffer>()
        const db = await utils.decodeRisuSave(save, { saveKV }) as any
        expect(db.username).toBe('kept')
        expect(db.characters.map((c: any) => c.name)).toEqual(['Alice'])
        expect(db).not.toHaveProperty('kv:example')
        expect(saveKV).toEqual(new Map([['kv:example', last], ['kv:__proto__', special]]))
        const encoded = utils.encodeDatabase(db, saveKV, 'compression')
        const next = new Map<string, Buffer>()
        expect(await utils.decodeRisuSave(encoded, { saveKV: next })).toEqual(db)
        expect(next).toEqual(saveKV)
    })

    it('keeps saves without namespaces in the existing MessagePack format', () => {
        const db = { username: 'test', characters: [] }
        expect(utils.encodeDatabase(db, new Map())).toEqual(Buffer.from(utils.encodeRisuSaveLegacy(db)))
    })

    it('fails on broken namespace data before a restore can replace the live DB', async () => {
        const valid = block(12, 'kv:a', { version: 1, entries: [] })
        const invalidGzip = Buffer.from(valid)
        invalidGzip[invalidGzip.length - 6] ^= 0xff
        for (const bad of [valid.subarray(0, -1), invalidGzip, block(12, 'kv:a', '{'), block(12, 'wrong', {})]) {
            const bytes = Buffer.concat([MAGIC_RISUSAVE, block(1, 'root', {}), bad])
            await expect(utils.decodeRisuSave(bytes)).rejects.toThrow('SaveKV')
        }
    })
})
