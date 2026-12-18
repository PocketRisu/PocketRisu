import { describe, it, expect } from 'vitest'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const utils = require('./utils.cjs') as typeof import('./utils.cjs')

const MAGIC_RISUSAVE = Buffer.from('RISUSAVE\0', 'latin1')

function makeBlock(type: number, name: string, payload: unknown) {
    const body = Buffer.from(JSON.stringify(payload), 'utf-8')
    const nameBuf = Buffer.from(name, 'utf-8')
    const head = Buffer.alloc(3 + nameBuf.length + 4)
    head[0] = type
    head[1] = 0
    head[2] = nameBuf.length
    nameBuf.copy(head, 3)
    head.writeUInt32LE(body.length, 3 + nameBuf.length)
    return Buffer.concat([head, body])
}

describe('utils RisuSaveDecoder default botPreset cloning', () => {
    it('does not share nested presetTemplate objects across decodes', async () => {
        const save = Buffer.concat([
            MAGIC_RISUSAVE,
            makeBlock(utils.RisuSaveType.ROOT, 'root', { characters: [] }),
        ])

        const db1 = await utils.decodeRisuSave(save)
        db1.botPresets[0].bias.push(['leaked', -100])
        db1.botPresets[0].ooba.formating.header = 'MUTATED_HEADER'

        const db2 = await utils.decodeRisuSave(save)
        expect(db2.botPresets[0].bias).toEqual([])
        expect(db2.botPresets[0].ooba.formating.header).not.toBe('MUTATED_HEADER')
    })
})
