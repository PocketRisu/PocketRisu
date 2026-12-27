import { writeFile } from 'node:fs/promises'
import { join } from 'node:path'
import { expect, test } from 'vitest'
import { spawnServer } from './helpers/spawnServer'
import { createClient } from './helpers/client'
import { encodeBackup } from './helpers/encode'
import { normalizeBackup } from './helpers/normalize'

function block(type: number, name: string, value: unknown) {
    const bytes = Buffer.from(JSON.stringify(value))
    const length = Buffer.alloc(4)
    length.writeUInt32LE(bytes.length)
    return Buffer.concat([Buffer.from([type, 0, Buffer.byteLength(name)]), Buffer.from(name), length, bytes])
}

const onboarding = {
    enabled: true, mode: 'html', questions: [], html: '<div>{{getvar::role}}</div>',
    fullCustomHTML: true, floatingButton: true, floatingButtonHTML: '<b>Open</b>',
}
const chat = (id: string) => block(3, 'chat-a-' + id, {
    v: 1, chaId: 'a', chatId: id, chat: {
        id, name: id, message: [{ role: 'char', data: id }],
        ...(id === 'first' ? { onboardingDone: true, scriptstate: { $role: 'mage' } } : {}),
    },
})
const save = Buffer.concat([
    Buffer.from('RISUSAVE\0'),
    block(1, 'root', { username: 'test', splitChatSaving: true }),
    chat('first'),
    block(7, 'a', { chaId: 'a', name: 'Alice', type: 'character', chatPage: 1, onboarding,
        chats: { __risuSplitChats: 1, ids: ['second', 'first'] } }),
    chat('second'),
    chat('extra'),
])

test.each(['folder', 'backup'])('upstream split chats survive %s import and re-export', async mode => {
    const server = await spawnServer({
        seedSave: mode === 'folder' ? dir => writeFile(join(dir, Buffer.from('database/database.bin').toString('hex')), save) : undefined,
    })
    try {
        const client = await createClient(server.port, server.password)
        if (mode === 'backup') {
            expect((await client.importBackup(encodeBackup([{ name: 'database.risudat', data: save }]))).ok).toBe(true)
        }
        const read = await client.fetch('/api/read', {
            headers: { 'file-path': Buffer.from('database/database.bin').toString('hex') },
        })
        expect(read.ok).toBe(true)
        await read.arrayBuffer()
        const { raw } = normalizeBackup(await client.exportBackup())
        const [character] = raw.characters as any[]
        expect(character.chatPage).toBe(1)
        expect(character.onboarding).toEqual(onboarding)
        expect(character.chats[1]).toMatchObject({ onboardingDone: true, scriptstate: { $role: 'mage' } })
        expect(character.chats[0].onboardingDone).toBeUndefined()
        expect(character.chats.map(c => [c.id, c.message[0].data])).toEqual([
            ['second', 'second'], ['first', 'first'], ['extra', 'extra'],
        ])
    } finally {
        await server.cleanup()
    }
})
