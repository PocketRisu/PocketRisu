import { expect, it, vi } from 'vitest'
import { DBState } from '../stores.svelte'
import { loadLoreBookV3Prompt } from './lorebook.svelte'

vi.mock('../stores.svelte', async () => {
    const { readable } = await import('svelte/store')
    const message = ['orchid', 'rose', 'lily', 'iris'].map(data => ({ role: 'user', data }))
    return {
        selectedCharID: readable(0),
        DBState: { db: {
            loreBookToken: 100,
            characters: [{
                chatPage: 0,
                chats: [{ message }],
                loreSettings: { recursiveScanning: false },
                globalLore: [{ key: 'orchid', content: 'First' }, { key: 'iris', content: 'Last' }],
            }],
        } },
    }
})
vi.mock('./modules', () => ({ getModuleLorebooks: () => [] }))
vi.mock('../tokenizer', () => ({ tokenize: () => 1 }))
vi.mock('../parser/parser.svelte', () => ({ risuChatParser: (text: string) => text }))
vi.mock('../parser/chatVar.svelte', () => ({}))
vi.mock('../storage/database.svelte', () => ({}))
vi.mock('../util', () => ({}))
vi.mock('../alert', () => ({}))
vi.mock('../globalApi.svelte', () => ({}))
vi.mock('../../lang', () => ({}))

it.each([
    { depth: 5, expected: ['First', 'Last'] },
    { depth: 4, expected: ['First', 'Last'] },
    { depth: 3, expected: ['Last'] },
    { depth: 0, expected: [] },
])('scans four messages with lorebook depth $depth', async ({ depth, expected }) => {
    DBState.db.loreBookDepth = depth
    const { actives } = await loadLoreBookV3Prompt()
    expect(actives.map(entry => entry.prompt).sort()).toEqual(expected)
})
