import { get, writable } from 'svelte/store'
import { beforeEach, describe, expect, test, vi } from 'vitest'

const state = vi.hoisted(() => ({
    db: {
        modules: [] as any[],
        enabledModules: [] as string[],
        personas: [] as any[],
        characters: [] as any[],
        moduleIntergration: '',
    },
    currentChar: null as any,
    currentChat: null as any,
    selectedFile: null as { name: string; data: Uint8Array } | null,
    notifySuccessCalls: 0,
    alertErrorCalls: 0,
}))

vi.mock('src/lang', () => ({
    language: {
        errors: { noData: 'no data' },
        successImport: 'imported',
        successExport: 'exported',
        successApplyModule: 'applied',
        lowLevelAccessConfirm: 'confirm?',
    },
}))
vi.mock('../alert', () => ({
    alertClear: () => {},
    alertConfirm: async () => true,
    alertError: () => { state.alertErrorCalls++ },
    alertModuleSelect: async () => null,
    alertNormal: () => {},
    alertStore: { set: () => {} },
    alertWait: () => {},
    notifySuccess: () => { state.notifySuccessCalls++ },
}))
vi.mock('../storage/database.svelte', () => ({
    getCurrentCharacter: () => state.currentChar,
    getCurrentChat: () => state.currentChat,
    getDatabase: () => state.db,
    setCurrentCharacter: () => {},
    setDatabase: () => {},
}))
vi.mock('../globalApi.svelte', () => ({
    AppendableBuffer: class {},
    downloadFile: async () => {},
    forageStorage: {},
    loadAssetManifestItems: async () => [],
    LocalWriter: class {},
    readImage: async () => new Uint8Array(),
    saveAsset: async () => 'assets/x.png',
    VirtualWriter: class {},
}))
vi.mock('../util', () => ({
    checkPersonaBinded: (targetChat?: any) => {
        const chat = targetChat ?? state.currentChat
        if (!chat?.bindedPersona) return null
        return state.db.personas.find((p) => p.id === chat.bindedPersona) ?? null
    },
    selectSingleFile: async () => state.selectedFile,
    sleep: async () => {},
}))
vi.mock('./lorebook.svelte', () => ({ convertExternalLorebook: () => [] }))
vi.mock('../media', () => ({ compressImage: async (d: Uint8Array) => d }))
vi.mock('../rpack/rpack_js', () => ({
    decodeRPack: async (d: Uint8Array) => d,
    encodeRPack: async (d: Uint8Array) => d,
}))
const HideIconStore = writable(false)
const moduleBackgroundEmbedding = writable('')
const ReloadGUIPointer = writable(0)
vi.mock('../stores.svelte', () => ({
    HideIconStore,
    moduleBackgroundEmbedding,
    ReloadGUIPointer,
    selectedCharID: writable(0),
    DBState: { get db() { return state.db } },
}))
vi.mock('../interchangeability', () => ({
    convertCharacterToModule: (c: any) => c,
    convertModuleToCharacter: (m: any) => m,
}))
vi.mock('../characterCards', () => ({
    exportCharacterCard: async () => {},
    importCharacterProcess: async () => null,
}))

const { importModule, moduleUpdate, getModules, refreshModules } = await import('./modules')

beforeEach(() => {
    state.db.modules = []
    state.db.enabledModules = []
    state.db.personas = []
    state.db.characters = []
    state.db.moduleIntergration = ''
    state.currentChar = null
    state.currentChat = null
    state.selectedFile = null
    state.notifySuccessCalls = 0
    state.alertErrorCalls = 0
    HideIconStore.set(false)
    moduleBackgroundEmbedding.set('')
    ReloadGUIPointer.set(0)
    refreshModules()
})

describe('modules core regressions', () => {
    test('importModule does not push undefined into db.modules or notify success when .risum is invalid', async () => {
        // Invalid magic byte (0 instead of 111) causes readModule() to fail validation and return undefined
        state.selectedFile = { name: 'broken.risum', data: new Uint8Array([0, 0, 0, 0]) }

        await importModule()

        expect(state.db.modules).toEqual([])
        expect(state.notifySuccessCalls).toBe(0)
        expect(state.alertErrorCalls).toBeGreaterThan(0)
    })

    test('moduleUpdate clears moduleBackgroundEmbedding when no active module defines backgroundEmbedding', () => {
        state.db.modules = [{
            id: 'mod-bg',
            name: 'Theme Mod',
            description: '',
            backgroundEmbedding: '<style>.custom-bg{color:red}</style>',
        }]
        state.db.enabledModules = ['mod-bg']

        moduleUpdate()
        expect(get(moduleBackgroundEmbedding)).toContain('.custom-bg')

        // Disable the module — backgroundEmbedding must be cleared, not stuck forever
        state.db.enabledModules = []
        refreshModules()
        moduleUpdate()
        expect(get(moduleBackgroundEmbedding)).toBe('')
    })

    test('getModules(targetChar, targetChat) resolves the target chat persona embedded module instead of the UI active chat persona', () => {
        const personaA = {
            id: 'persona-a',
            name: 'Persona A',
            embeddedModule: { id: '$embedded', name: 'Mod A', description: 'from A' },
        }
        const personaB = {
            id: 'persona-b',
            name: 'Persona B',
            embeddedModule: { id: '$embedded', name: 'Mod B', description: 'from B' },
        }
        state.db.personas = [personaA, personaB]

        const chatA = { id: 'chat-a', bindedPersona: 'persona-a', modules: [] } as any
        const chatB = { id: 'chat-b', bindedPersona: 'persona-b', modules: [] } as any
        const charA = { chaId: 'char-a', modules: [], chats: [chatA], chatPage: 0 } as any
        const charB = { chaId: 'char-b', modules: [], chats: [chatB], chatPage: 0 } as any

        // UI currently has chatA selected, while background request queries modules for chatB
        state.currentChar = charA
        state.currentChat = chatA

        const modsForB = getModules(charB, chatB)
        expect(modsForB.map((m) => m.name)).toEqual(['Mod B'])
    })
})
