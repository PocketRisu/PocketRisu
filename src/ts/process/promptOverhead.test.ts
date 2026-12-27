import { expect, test, vi } from 'vitest'
import { estimateHypaV3MaxMemoryRatio } from './promptOverhead'

const { db, char } = vi.hoisted(() => ({
    db: { aiModel: 'gpt', maxContext: 1000, maxResponse: 80, mainPrompt: '', globalNote: '',
        loreBookToken: 3, promptSettings: { trimStartNewChat: true } },
    char: { desc: 'text', firstMessage: 'hi', chatPage: 0, globalLore: [{ content: 'abcdef' }],
        chats: [{ fmIndex: -1, message: [
            { role: 'char', data: 'old' },
            { role: 'char', data: 'reset', disabled: 'allBefore' },
            { role: 'char', data: '<Thoughts>a<Thoughts>b</Thoughts>c</Thoughts>new' },
            { role: 'user', data: 'skip', disabled: true },
        ] }] },
}))
vi.mock('../storage/database.svelte', () => ({ getDatabase: () => db, getCurrentCharacter: () => char }))
vi.mock('../tokenizer', () => ({
    ChatTokenizer: class { tokenizeChat(entry: {content: string}) { return entry.content.length } },
}))
vi.mock('../parser/chatML', () => ({ parseChatML: () => [] }))
vi.mock('./scripts', () => ({ risuChatParser: (value: string) => value }))
vi.mock('./exampleMessages', () => ({ exampleMessage: () => [] }))
vi.mock('../util', () => ({ getUserName: () => 'user', getAuthorNoteDefaultText: () => '' }))
vi.mock('./modules', () => ({ getModuleLorebooks: () => [] }))

test('estimates the edited query size using enabled messages, capped lore, and response reserves', async () => {
    const one = await estimateHypaV3MaxMemoryRatio(1)
    const three = await estimateHypaV3MaxMemoryRatio(3)
    expect(one.items.find(i => i.key === 'recentChats')?.tokens).toBe(3)
    expect(one.items.find(i => i.key === 'lorebook')?.tokens).toBe(3)
    expect(three.total - one.total).toBe(2 * db.maxResponse)
    expect(three.total).toBe(three.items.reduce((sum, item) => sum + item.tokens, 0))
    expect(three.maxMemoryRatio).toBe((1000 - three.total) / 1000)
    expect((await estimateHypaV3MaxMemoryRatio(20)).maxMemoryRatio).toBe(0)
})
