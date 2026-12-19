import { expect, test, vi } from 'vitest'
import { decodeRisuSave } from './risuSave'

vi.mock('./database.svelte', () => ({ createBotPresetTemplate: () => ({}) }))
vi.mock('./chatStorage', () => ({}))
vi.mock('../globalApi.svelte', () => ({}))

function block(type: number, value: unknown) {
    const data = Buffer.from(JSON.stringify(value))
    const head = Buffer.from([type, 0, 1, 97, 0, 0, 0, 0])
    head.writeUInt32LE(data.length, 4)
    return Buffer.concat([head, data])
}
const chat = (chaId: string, text: string) => block(3, {
    v: 1, chaId, chatId: 'b', chat: { message: [{ role: 'char', data: text }] },
})

test('split order, missing chat, duplicate IDs, orphan and legacy arrays survive together', async () => {
    const db = await decodeRisuSave(Buffer.concat([
        Buffer.from('RISUSAVE\0'),
        chat('a', 'one'),
        block(7, { chaId: 'a', chatPage: 4, chats: { __risuSplitChats: 1, ids: ['missing', 'b'] } }),
        block(7, { chaId: 'legacy', chats: [{ id: 'old', message: [] }] }),
        chat('a', 'two'),
        chat('lost', 'three'),
    ]))
    const [a, legacy, recovered] = db.characters
    expect(a.chatPage).toBe(0)
    expect(a.chats[0].message[0].data).toContain('missing')
    expect(a.chats.slice(1).map(c => c.message[0].data)).toEqual(['one', 'two'])
    expect(legacy.chats[0].id).toBe('old')
    expect(recovered.chaId).toBe('lost')
    expect(recovered.chats[0].message[0].data).toBe('three')
})
