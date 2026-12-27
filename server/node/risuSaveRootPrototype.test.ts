import { describe, expect, it } from 'vitest'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const utils = require('./utils.cjs') as typeof import('./utils.cjs')

describe('RisuSaveDecoder ROOT prototype guard', () => {
    it('strips prototype pollution keys from ROOT blocks', async () => {
        const payload = Buffer.from(
            '{"ok":1,"__proto__":{"p":1},"constructor":{"c":1},"prototype":{"pr":1}}',
            'utf-8',
        )
        const name = Buffer.from('root', 'utf-8')
        const header = Buffer.from('RISUSAVE\0', 'utf-8')
        const lenBuf = Buffer.alloc(4)
        lenBuf.writeUInt32LE(payload.length, 0)
        const raw = Buffer.concat([header, Buffer.from([1, 0, name.length]), name, lenBuf, payload])

        const decoded = await utils.decodeRisuSave(raw) as Record<string, unknown>
        expect(decoded.ok).toBe(1)
        expect(Object.hasOwn(decoded, '__proto__')).toBe(false)
        expect(Object.hasOwn(decoded, 'constructor')).toBe(false)
        expect(Object.hasOwn(decoded, 'prototype')).toBe(false)
        expect(({} as Record<string, unknown>).p).toBeUndefined()
    })
})
