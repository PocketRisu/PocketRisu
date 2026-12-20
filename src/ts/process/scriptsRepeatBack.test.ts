import { writable } from 'svelte/store'
import { beforeEach, describe, expect, test, vi } from 'vitest'

vi.mock('./boundedRegex', () => ({
    boundedRegex: async (op: string, pattern: string, flags: string, input: string, replacement = '') => {
        const re = new RegExp(pattern, flags)
        if (op === 'test') return re.test(input)
        if (op === 'match') return input.match(re)
        if (op === 'replace') return input.replace(re, replacement)
        throw new Error(`unexpected op ${op}`)
    },
}))
vi.mock('../stores.svelte', () => ({
    CharEmotion: writable({}),
    selectedCharID: writable(0),
    DBState: { db: { characters: [] } },
}))
let dbRef: any
vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => dbRef,
    getCurrentCharacter: () => null,
    getCurrentChat: () => null,
}))
vi.mock('../globalApi.svelte', () => ({
    downloadFile: async () => {},
    loadAssetManifestItems: async () => [],
}))
vi.mock('../alert', () => ({
    alertConfirm: async () => true,
    alertError: () => {},
    notifySuccess: () => {},
}))
vi.mock('src/lang', () => ({ language: { successExport: 'ok', regexDeleteAllConfirm: () => '' } }))
vi.mock('../util', () => ({ selectSingleFile: async () => null }))
vi.mock('../parser/parser.svelte', () => ({
    assetRegex: /{{(asset|emotion|audio|bg|bgm|video|video-img|image|img|path|raw|source)::(.+?)}}/g,
    risuChatParser: (text: string) => text,
}))
vi.mock('../parser/assetListHydration', () => ({
    hydrateAssetListsForCbs: async () => {},
}))
vi.mock('./modules', () => ({
    getModuleAssets: () => [],
    getModuleRegexScripts: () => [],
    getModules: () => [],
}))
vi.mock('./memory/hypamemory', () => ({ HypaProcesser: class {} }))
vi.mock('./scriptings', () => ({
    runLuaEditTrigger: async (_char: any, _mode: any, data: string) => data,
}))
vi.mock('../plugins/plugins.svelte', () => ({
    pluginV2: {
        editinput: new Set(),
        editoutput: new Set(),
        editprocess: new Set(),
        editdisplay: new Set(),
    },
}))
vi.mock('./triggers', () => ({ runTrigger: async () => null }))

const { processScriptFull, resetScriptCache } = await import('./scripts')

function makeChar() {
    return {
        type: 'character',
        chaId: 'c1',
        customscript: [{
            comment: 'repeat',
            in: 'word',
            out: '@@repeat_back end',
            type: 'editoutput',
            flag: 'g',
            ableFlag: true,
        }],
        additionalAssets: [],
        emotionImages: [],
    } as any
}

beforeEach(() => {
    resetScriptCache()
    dbRef = { presetRegex: [], dynamicAssets: false, characters: [] }
})

describe('processScriptFull @@repeat_back', () => {
    test('does not crash when the selected character is missing', async () => {
        dbRef.characters = []
        const result = await processScriptFull(makeChar(), 'hello', 'editoutput', 2)
        expect(result.data).toBe('hello')
    })

    test('appends the matched message when the chat exists', async () => {
        const char = makeChar()
        dbRef.characters = [{
            chaId: 'c1',
            chatPage: 0,
            firstMessage: 'word',
            alternateGreetings: [],
            chats: [{ id: 'ch1', fmIndex: -1, message: [{ role: 'char', data: 'word' }] }],
        }]
        const result = await processScriptFull(char, 'hello', 'editoutput', 0)
        expect(result.data).toBe('helloword')
    })
})