import { writable } from 'svelte/store'
import { beforeEach, describe, expect, test, vi } from 'vitest'

vi.mock('./boundedRegex', () => ({
    boundedRegex: async (op: string, pattern: string, flags: string, input: string, replacement = '') => {
        const re = new RegExp(pattern, flags)
        if (op === 'test') return re.test(input)
        if (op === 'match') return input.match(re)
        if (op === 'matchAll') {
            const gFlags = flags.includes('g') ? flags : flags + 'g'
            const matches = Array.from(input.matchAll(new RegExp(pattern, gFlags)))
            return flags.includes('g') ? matches : matches.slice(0, 1)
        }
        if (op === 'replace') return input.replace(re, replacement)
        throw new Error(`unexpected op ${op}`)
    },
}))
vi.mock('../stores.svelte', () => ({
    CharEmotion: writable({}),
    selectedCharID: writable(0),
    DBState: { db: { characters: [] } },
}))
vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => ({ presetRegex: [], dynamicAssets: false, characters: [] }),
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

beforeEach(() => {
    resetScriptCache()
})

describe('processScriptFull @@move_top / @@move_bottom named capture groups', () => {
    test('substitutes $<groupName> captures instead of calling parseInt on the group name', async () => {
        const char = {
            type: 'character',
            chaId: 'c1',
            customscript: [{
                comment: 'move status header',
                in: '\\[STATUS:(?<hp>\\d+)/(?<mp>\\d+)\\]',
                out: '@@move_top [HP=$<hp> MP=$<mp>]',
                type: 'editdisplay',
                ableFlag: false,
                flag: '',
            }],
        } as any

        const result = await processScriptFull(char, 'Story text [STATUS:80/45]', 'editdisplay')
        expect(result.data).toBe('[HP=80 MP=45]\nStory text ')
    })

    test('supports empty-string named capture values in @@move_bottom', async () => {
        const char = {
            type: 'character',
            chaId: 'c1',
            customscript: [{
                comment: 'move tag',
                in: '<tag(?<attr>[^>]*)>',
                out: '@@move_bottom TAG($<attr>)',
                type: 'editdisplay',
                ableFlag: false,
                flag: '',
            }],
        } as any

        const result = await processScriptFull(char, 'Hello <tag>', 'editdisplay')
        expect(result.data).toBe('Hello \nTAG()')
    })
})
