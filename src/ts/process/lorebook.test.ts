import { writable } from 'svelte/store'
import { beforeEach, describe, expect, test, vi } from 'vitest'

const state = vi.hoisted(() => ({
    char: null as any,
}))

vi.mock('./boundedRegex', () => ({
    boundedRegex: async (op: string, pattern: string, flags: string, input: string) => {
        const re = new RegExp(pattern, flags)
        if (op === 'test') return re.test(input)
        throw new Error(`unexpected op ${op}`)
    },
}))
vi.mock('../parser/chatVar.svelte', () => ({
    getChatVar: () => '',
    setChatVar: () => {},
}))
vi.mock('../stores.svelte', () => ({
    selectedCharID: writable(0),
    DBState: {
        get db() {
            return {
                characters: [state.char],
                username: 'User',
                loreBookDepth: 5,
                loreBookToken: 2000,
            }
        },
    },
}))
vi.mock('../tokenizer', () => ({
    tokenize: async (text: string) => text.length,
}))
vi.mock('../parser/parser.svelte', () => ({
    risuChatParser: (text: string) => text,
}))
vi.mock('../util', () => ({
    findCharacterbyId: () => null,
    pickHashRand: () => 0.5,
    selectSingleFile: async () => null,
}))
vi.mock('../alert', () => ({
    alertError: () => {},
    notifySuccess: () => {},
}))
vi.mock('../../lang', () => ({ language: { successExport: 'ok' } }))
vi.mock('../globalApi.svelte', () => ({
    downloadFile: async () => {},
    saveAsset: async () => '',
}))
vi.mock('../storage/database.svelte', () => ({}))
vi.mock('./modules', () => ({
    getModuleLorebooks: () => [],
}))

const { loadLoreBookV3Prompt } = await import('./lorebook.svelte')

function makeChar(globalLore: any[], messages: { role: 'user' | 'char'; data: string }[]) {
    return {
        chaId: 'char-1',
        name: 'Alice',
        globalLore,
        chatPage: 0,
        chats: [{
            id: 'chat-1',
            fmIndex: -1,
            localLore: [],
            message: messages,
        }],
    }
}

beforeEach(() => {
    state.char = makeChar([], [])
})

describe('loadLoreBookV3Prompt @@exclude_keys_all', () => {
    test('excludes entry when exclude keys appear across different messages in the scan window', async () => {
        state.char = makeChar(
            [{
                key: 'dragon',
                comment: 'Dragon Entry',
                content: '@@exclude_keys_all fire,ice\nDragon lore',
                mode: 'normal',
                insertorder: 100,
                alwaysActive: false,
                secondkey: '',
                selective: false,
            }],
            [
                { role: 'user', data: 'I saw a dragon with fire' },
                { role: 'char', data: 'The ice melted away' },
            ],
        )

        // Both "fire" (msg 0) and "ice" (msg 1) appear within the scan depth,
        // so @@exclude_keys_all fire,ice MUST exclude the entry.
        const res = await loadLoreBookV3Prompt()
        expect(res.actives).toHaveLength(0)
    })

    test('excludes entry when all exclude keys appear in one message even if another message in scan window lacks them', async () => {
        state.char = makeChar(
            [{
                key: 'dragon',
                comment: 'Dragon Entry',
                content: '@@exclude_keys_all fire,ice\nDragon lore',
                mode: 'normal',
                insertorder: 100,
                alwaysActive: false,
                secondkey: '',
                selective: false,
            }],
            [
                { role: 'user', data: 'dragon with fire and ice' },
                { role: 'char', data: 'hello there' },
            ],
        )

        const res = await loadLoreBookV3Prompt()
        expect(res.actives).toHaveLength(0)
    })

    test('keeps entry active when only some exclude keys appear across the scan window', async () => {
        state.char = makeChar(
            [{
                key: 'dragon',
                comment: 'Dragon Entry',
                content: '@@exclude_keys_all fire,ice\nDragon lore',
                mode: 'normal',
                insertorder: 100,
                alwaysActive: false,
                secondkey: '',
                selective: false,
            }],
            [
                { role: 'user', data: 'dragon with fire' },
                { role: 'char', data: 'nothing cold here' },
            ],
        )

        const res = await loadLoreBookV3Prompt()
        expect(res.actives).toHaveLength(1)
        expect(res.actives[0].prompt).toBe('Dragon lore')
    })

    test('excludes regex entry only when ALL exclude regexes match (not just one)', async () => {
        state.char = makeChar(
            [{
                key: '/dragon/i',
                comment: 'Regex Dragon',
                content: '@@exclude_keys_all /fire/i,/ice/i\nRegex dragon lore',
                mode: 'normal',
                insertorder: 100,
                alwaysActive: false,
                secondkey: '',
                selective: false,
                useRegex: true,
            }],
            [
                { role: 'user', data: 'dragon with fire only' },
            ],
        )

        // Only /fire/i matches, /ice/i does NOT match -> must NOT be excluded!
        const resPartial = await loadLoreBookV3Prompt()
        expect(resPartial.actives).toHaveLength(1)

        // Now both /fire/i and /ice/i match across the window -> MUST be excluded!
        state.char = makeChar(
            [{
                key: '/dragon/i',
                comment: 'Regex Dragon',
                content: '@@exclude_keys_all /fire/i,/ice/i\nRegex dragon lore',
                mode: 'normal',
                insertorder: 100,
                alwaysActive: false,
                secondkey: '',
                selective: false,
                useRegex: true,
            }],
            [
                { role: 'user', data: 'dragon with fire' },
                { role: 'char', data: 'and ice' },
            ],
        )
        const resAll = await loadLoreBookV3Prompt()
        expect(resAll.actives).toHaveLength(0)
    })
})
