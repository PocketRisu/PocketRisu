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

it('scans only the selected greeting within the search window and never edits the chat', async () => {
    const db = DBState.db
    const original = db.characters[0]
    const names = ['은하역', '달빛항', '겨울섬']
    const char = structuredClone(original)
    char.name = '나리'
    char.firstMessage = names[0]
    char.alternateGreetings = names.slice(1)
    char.globalLore = names.map(key => ({ ...original.globalLore[0], key, content: key }))
    db.characters[0] = char
    const chat = char.chats[0]
    const originalDepth = db.loreBookDepth
    const log = vi.spyOn(console, 'log').mockImplementation(() => {})
    try {
        for (const enabled of [undefined, false, true]) {
            char.loreSettings.nodeOnlyScanGreeting = enabled
            for (const index of [-1, 0, 1, 3, undefined]) {
                chat.fmIndex = index
                for (const length of [0, 1, 4, 5, 6]) {
                    for (const mode of ['normal', 'disabled', 'reset']) {
                        if (!length && mode === 'reset') continue
                        chat.firstMessageDisabled = mode === 'disabled'
                        chat.message = Array.from({ length }, (_, i) => ({
                            role: 'user', data: '주위를 둘러본다.',
                            disabled: i === 0 && mode === 'reset' ? 'allBefore' : undefined,
                        }))
                        const before = structuredClone(chat)
                        for (const depth of [0, 1, 2, 4, 5, 6, 10]) {
                            db.loreBookDepth = depth
                            const visible = enabled && mode === 'normal' && depth > length &&
                                index !== undefined && index >= -1 && index < char.alternateGreetings.length
                            const { actives } = await loadLoreBookV3Prompt()
                            expect(actives.map(entry => entry.prompt), JSON.stringify({ enabled, index, length, mode, depth }))
                                .toEqual(visible ? [names[index + 1]] : [])
                        }
                        expect(chat).toEqual(before)
                    }
                }
            }
        }
    } finally {
        db.characters[0] = original
        db.loreBookDepth = originalDepth
        log.mockRestore()
    }
})

it('applies per-entry scan depth, secondary keys and regular expressions to the greeting', async () => {
    const db = DBState.db
    const original = db.characters[0]
    const char = structuredClone(original)
    char.firstMessage = 'Welcome to Silver Station'
    char.chats[0].fmIndex = -1
    char.loreSettings = { scanDepth: 4, tokenBudget: 100, recursiveScanning: false, nodeOnlyScanGreeting: true }
    char.globalLore = [
        { ...original.globalLore[0], key: 'silver', content: 'outside' },
        { ...original.globalLore[0], key: 'silver', content: '@@scan_depth 5\nboth', selective: true, secondkey: 'iris' },
        { ...original.globalLore[0], key: '/silver station/i', content: '@@scan_depth 5\nregex', useRegex: true },
    ]
    db.characters[0] = char
    try {
        const { actives } = await loadLoreBookV3Prompt()
        expect(actives.map(entry => entry.prompt.trim()).sort()).toEqual(['both', 'regex'])
    } finally {
        db.characters[0] = original
    }
})
