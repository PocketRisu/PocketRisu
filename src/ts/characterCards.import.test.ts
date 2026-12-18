import { beforeEach, describe, expect, test, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
    db: {
        characters: [] as any[],
        statics: { imports: 0 },
    } as any,
    alertError: vi.fn(),
    notifySuccess: vi.fn(),
    alertConfirm: vi.fn(async () => true),
}))

vi.mock('src/lang', () => ({
    language: new Proxy({}, { get: (_t, key) => String(key) }),
}))
vi.mock('./alert', () => ({
    alertCardExport: vi.fn(),
    alertConfirm: mocks.alertConfirm,
    alertError: mocks.alertError,
    alertInput: vi.fn(),
    alertNormal: vi.fn(),
    alertStore: { set: vi.fn() },
    alertTOS: vi.fn(),
    alertWait: vi.fn(),
    notifySuccess: mocks.notifySuccess,
    notifyError: vi.fn(),
}))
vi.mock('./storage/database.svelte', () => ({
    defaultSdDataFunc: () => ({}),
    setDatabase: vi.fn(),
    setDatabaseLite: vi.fn(),
    getDatabase: () => mocks.db,
    appVer: '1.0.0',
    newChatModelDefaults: () => ({}),
    importPreset: vi.fn(),
}))
vi.mock('./util', async (importOriginal) => {
    const actual = await importOriginal<typeof import('./util')>()
    return {
        ...actual,
        selectFileByDom: vi.fn(),
    }
})
vi.mock('./characters', () => ({
    characterFormatUpdate: vi.fn(),
}))
vi.mock('./globalApi.svelte', () => ({
    AppendableBuffer: class {},
    BlankWriter: class {},
    checkCharOrder: vi.fn(),
    downloadFile: vi.fn(),
    forageStorage: {},
    loadAsset: vi.fn(),
    loadAssetManifestItems: vi.fn(),
    LocalWriter: class {},
    readImage: vi.fn(),
    saveAsset: vi.fn(async () => 'asset-id'),
    VirtualWriter: class {},
}))
vi.mock('./media', () => ({
    compressImage: vi.fn(),
    getImageType: vi.fn(),
}))
vi.mock('./stores.svelte', () => {
    const { writable } = require('svelte/store')
    return {
        DBState: { db: mocks.db },
        selectedCharID: writable(0),
    }
})
vi.mock('./routing', () => ({
    openSettings: vi.fn(),
    SettingsRoute: {},
}))
vi.mock('./parser/parser.svelte', () => ({
    hasher: vi.fn(),
}))
vi.mock('./process/files/inlays', () => ({
    reencodeImage: vi.fn(),
}))
vi.mock('./pngChunk', () => ({
    PngChunk: {},
}))
vi.mock('./process/processzip', () => ({
    CharXImporter: class {},
    CharXSkippableChecker: class {},
    CharXWriter: class {},
}))
vi.mock('./process/modules', () => ({
    exportModuleLegacy: vi.fn(),
    readModule: vi.fn(),
}))
vi.mock('./realmBlocking', () => ({
    filterBlockedRealmCards: vi.fn(),
    isRealmCreatorBlocked: vi.fn(),
}))
vi.mock('./onboarding', () => ({
    normalizeOnboarding: (v: unknown) => v,
}))

import { createBaseV3, importCharacterProcess } from './characterCards'

describe('characterCards missing extensions and character_version handling', () => {
    beforeEach(() => {
        mocks.db.characters = []
        mocks.db.statics = { imports: 0 }
        mocks.alertError.mockReset()
        mocks.notifySuccess.mockReset()
    })

    test('importCharacterProcess succeeds when CCv2 card omits extensions and character_version', async () => {
        const card = {
            spec: 'chara_card_v2',
            spec_version: '2.0',
            data: {
                name: 'NoExtensionsChar',
                description: 'Desc',
                first_mes: 'Hello',
            },
        }
        const raw = new TextEncoder().encode(JSON.stringify(card))
        await importCharacterProcess({ name: 'card.json', data: raw })
        expect(mocks.db.characters).toHaveLength(1)
        expect(mocks.db.characters[0].name).toBe('NoExtensionsChar')
        expect(mocks.db.characters[0].characterVersion).toBe('')
    })

    test('createBaseV3 emits empty string instead of "undefined" when character_version is missing', () => {
        const v3 = createBaseV3({
            name: 'V3Char',
            desc: '',
            personality: '',
            scenario: '',
            firstMessage: '',
            exampleMessage: '',
            creatorNotes: '',
            systemPrompt: '',
            replaceGlobalNote: '',
            alternateGreetings: [],
            globalLore: [],
            tags: [],
            additionalData: {},
        } as any)
        expect(v3.data.character_version).toBe('')
    })
})
