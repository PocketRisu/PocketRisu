import { beforeEach, describe, expect, test, vi } from 'vitest'

const state = {
    db: {
        characters: [] as any[],
        personas: [] as any[],
        characterOrder: [] as any[],
    },
    inlays: new Map<string, any>(),
    inlayMetas: new Map<string, any>(),
    personaChunks: new Map<string, string>(),
    unzipped: {} as Record<string, Uint8Array>,
    onConfirm: null as (() => void) | null,
    onReadGenerator: null as (() => void) | null,
}

const trackCharacterForSave = vi.fn()
const trackChatForSave = vi.fn()
const requestImmediateSave = vi.fn(async () => {})
const checkCharOrder = vi.fn()
const alertConfirm = vi.fn(async () => {
    state.onConfirm?.()
    return true
})
const setInlayAsset = vi.fn(async (id: string, asset: any) => {
    state.inlays.set(id, asset)
})
const setInlayMeta = vi.fn(async (id: string, meta: any) => {
    state.inlayMetas.set(id, meta)
})

vi.mock('./alert', () => ({
    alertConfirm,
    alertError: vi.fn(),
    alertStore: { set: vi.fn() },
    alertWait: vi.fn(),
    notifySuccess: vi.fn(),
}))

vi.mock('./characterCards', () => ({
    exportCharacterCard: vi.fn(),
    importCharacterProcess: vi.fn(),
}))

vi.mock('./globalApi.svelte', () => ({
    LocalWriter: class {},
    VirtualWriter: class {},
    AppendableBuffer: class {},
    readImage: vi.fn(),
    checkCharOrder,
    requestImmediateSave,
    trackCharacterForSave,
    trackChatForSave,
}))

vi.mock('src/lang', () => ({
    language: {
        characterPackageProgressReading: 'Reading',
        characterPackageInvalidZip: 'Invalid zip',
        characterPackageImportSummary: 'Summary',
        characterPackageCharacter: 'Character',
        characterPackageEmpty: 'Empty',
        characterPackageChats: 'Chats',
        characterPackageChatCount: '',
        characterPackagePersona: 'Persona',
        characterPackageInlays: 'Inlays',
        characterPackageInlayCount: '',
        characterPackageEmptyWarning: 'Empty char',
        characterPackageImport: 'Import',
        characterPackageImportToChar: 'Import to char',
        characterPackageNameMismatch: 'Mismatch',
        characterPackageProgressImportChar: 'Importing char',
        characterPackageProgressImportPersona: 'Importing persona',
        characterPackageProgressImportChats: 'Importing chats',
        characterPackageProgressImportInlays: 'Importing inlays',
        characterPackageImportSuccess: 'Success',
    },
}))

vi.mock('./storage/database.svelte', () => ({
    getDatabase: () => state.db,
    setDatabase: (db: any) => { state.db = db },
    getCharacterByIndex: (i: number) => state.db.characters[i],
    saveImage: vi.fn(async () => 'saved-persona.png'),
    normalizeChat: (chat: any) => chat,
}))

vi.mock('./storage/chatStorage', () => ({
    fetchChatFromServer: vi.fn(),
}))

vi.mock('./util', () => ({
    selectFileByDom: vi.fn(async () => [{
        name: 'pkg.zip',
        size: 16,
        arrayBuffer: async () => new Uint8Array([1, 2, 3, 4]).buffer,
    }]),
}))

vi.mock('./characters', () => ({
    createBlankChar: () => ({
        chaId: 'new-char-id',
        name: '',
        chats: [{ id: 'blank-chat', message: [], note: '', name: 'Chat 1', localLore: [] }],
        chatFolders: [],
        chatPage: 0,
    }),
}))

vi.mock('./process/processzip', () => ({
    CharXWriter: class {},
    MAX_ARCHIVE_INPUT_BYTES: 1024 * 1024 * 10,
    unzipImportArchive: vi.fn(async () => state.unzipped),
}))

vi.mock('./process/files/inlays', () => ({
    getInlayAsset: vi.fn(),
    setInlayAsset,
    getInlayInfosBatch: vi.fn(async () => ({})),
    reencodeImage: vi.fn(async (bytes: Uint8Array) => bytes),
}))

vi.mock('./process/files/inlayMeta', () => ({
    getInlayMeta: vi.fn(),
    setInlayMeta,
}))

vi.mock('./pngChunk', () => ({
    PngChunk: {
        write: vi.fn(),
        readGenerator: async function* (bytes: Uint8Array) {
            state.onReadGenerator?.()
            const decoded = new TextDecoder().decode(bytes)
            yield { key: 'persona', value: decoded }
        },
    },
}))

const { importCharacterPackage, importPackageToCharacter } = await import('./characterPackage')

describe('characterPackage hardening', () => {
    beforeEach(() => {
        state.db = { characters: [], personas: [], characterOrder: [] }
        state.inlays.clear()
        state.inlayMetas.clear()
        state.unzipped = {}
        state.onConfirm = null
        state.onReadGenerator = null
        vi.clearAllMocks()
    })

    test('importInlays slices Uint8Array with non-zero byteOffset and derives mimeType from meta.type + ext', async () => {
        const enc = new TextEncoder()
        // Shared backing buffer with leading/trailing garbage bytes to detect `.buffer` misuse
        const backing = new Uint8Array([0xaa, 0xbb, 0x11, 0x22, 0x33, 0x44, 0xcc, 0xdd])
        const inlaySlice = backing.subarray(2, 6)
        expect(inlaySlice.byteOffset).toBe(2)
        expect(inlaySlice.byteLength).toBe(4)

        const personaCardB64 = Buffer.from(JSON.stringify({
            name: 'Persona A',
            personaPrompt: 'prompt',
            note: '',
        })).toString('base64')

        const manifest = {
            type: 'risuCharacterPackage',
            version: 1,
            createdAt: '2026-01-01T00:00:00.000Z',
            character: { name: 'PkgChar', file: '', isEmpty: true },
            personas: [{
                name: 'Persona A',
                originalId: 'orig-p1',
                file: 'personas/p1.png',
            }],
            chats: { count: 1, file: 'chats.json' },
            inlays: {
                count: 1,
                metaFile: 'inlays/meta.json',
                files: ['inlays/inlay-1.mp3'],
            },
        }

        const chatsPayload = {
            type: 'risuAllChats',
            ver: 2,
            data: [{
                id: 'old-chat-id',
                name: 'Imported Chat',
                note: '',
                localLore: [],
                bindedPersona: 'orig-p1',
                message: [{ role: 'char', data: 'Hello {{inlay::inlay-1}}' }],
            }],
        }

        const metaPayload = {
            'inlay-1': {
                name: 'voice-clip',
                ext: 'mp3',
                type: 'audio',
                createdAt: 12345,
            },
        }

        state.unzipped = {
            'manifest.json': enc.encode(JSON.stringify(manifest)),
            'personas/p1.png': enc.encode(personaCardB64),
            'chats.json': enc.encode(JSON.stringify(chatsPayload)),
            'inlays/meta.json': enc.encode(JSON.stringify(metaPayload)),
            'inlays/inlay-1.mp3': inlaySlice,
        }

        let charCountDuringPersonaImport = -1
        state.onReadGenerator = () => {
            charCountDuringPersonaImport = state.db.characters.length
        }

        const fakeFile = {
            name: 'pkg.zip',
            size: 16,
            arrayBuffer: async () => new Uint8Array([1, 2, 3]).buffer,
        } as unknown as File

        await importCharacterPackage(fakeFile)

        // Character must not be pushed into db.characters before personas & chats are populated
        expect(charCountDuringPersonaImport).toBe(0)
        expect(state.db.characters).toHaveLength(1)
        const importedChar = state.db.characters[0]
        expect(importedChar.chats).toHaveLength(1)
        const importedChatId = importedChar.chats[0].id

        // Save tracking & immediate save invoked for imported character and chat
        expect(trackCharacterForSave).toHaveBeenCalledWith(importedChar.chaId)
        expect(trackChatForSave).toHaveBeenCalledWith(importedChar.chaId, importedChatId)
        expect(requestImmediateSave).toHaveBeenCalled()

        // Binary inlay slice must preserve exact [0x11, 0x22, 0x33, 0x44] and audio/mp3 mimeType
        expect(setInlayAsset).toHaveBeenCalledTimes(1)
        const asset = state.inlays.get('inlay-1')
        expect(asset).toBeTruthy()
        expect(asset.type).toBe('audio')
        expect(asset.data).toBeInstanceOf(Blob)
        expect(asset.data.type).toBe('audio/mp3')
        expect(asset.data.size).toBe(4)
        expect(new Uint8Array(await asset.data.arrayBuffer())).toEqual(new Uint8Array([0x11, 0x22, 0x33, 0x44]))
    })

    test('importPackageToCharacter re-resolves targetChar by chaId after awaits and tracks appended chats', async () => {
        const enc = new TextEncoder()
        const targetChar = {
            chaId: 'target-cha-id',
            name: 'Target',
            chats: [{ id: 'existing-chat', name: 'Existing', message: [], note: '', localLore: [] }],
            chatFolders: [],
            chatPage: 0,
        }
        const intruderChar = {
            chaId: 'intruder-cha-id',
            name: 'Intruder',
            chats: [{ id: 'intruder-chat', name: 'IntruderChat', message: [], note: '', localLore: [] }],
            chatFolders: [],
            chatPage: 0,
        }
        state.db.characters = [targetChar]

        const manifest = {
            type: 'risuCharacterPackage',
            version: 1,
            createdAt: '2026-01-01T00:00:00.000Z',
            character: { name: 'Target', file: '', isEmpty: true },
            chats: { count: 1, file: 'chats.json' },
        }
        const chatsPayload = {
            type: 'risuAllChats',
            ver: 2,
            data: [{
                id: 'pkg-chat',
                name: 'Appended Chat',
                note: '',
                localLore: [],
                message: [{ role: 'user', data: 'hi' }],
            }],
        }
        state.unzipped = {
            'manifest.json': enc.encode(JSON.stringify(manifest)),
            'chats.json': enc.encode(JSON.stringify(chatsPayload)),
        }

        // Shift character indices during alertConfirm by inserting another character at index 0
        state.onConfirm = () => {
            if (!state.db.characters.includes(intruderChar)) {
                state.db.characters.unshift(intruderChar)
            }
        }

        await importPackageToCharacter(0)

        expect(intruderChar.chats).toHaveLength(1)
        expect(targetChar.chats).toHaveLength(2)
        expect(targetChar.chats[0].name).toBe('Appended Chat')
        expect(trackChatForSave).toHaveBeenCalledWith('target-cha-id', targetChar.chats[0].id)
        expect(requestImmediateSave).toHaveBeenCalled()
    })
})
