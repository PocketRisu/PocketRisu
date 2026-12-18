// @vitest-environment happy-dom

import { beforeEach, describe, expect, test, vi } from 'vitest'

const state = {
    db: {
        characters: [] as any[],
    },
    selectedFile: null as { name: string; data: Uint8Array } | null,
    selectChoices: [] as string[],
    downloaded: [] as { name: string; data: Uint8Array | string }[],
}

const alertError = vi.fn()
const notifySuccess = vi.fn()
const changeChatTo = vi.fn()
const downloadFile = vi.fn(async (name: string, data: Uint8Array | string) => {
    state.downloaded.push({ name, data })
})
const translateHTML = vi.fn(async (html: string) => `${html}<style>body{display:none}</style>`)

vi.mock('./storage/database.svelte', () => ({
    saveImage: vi.fn(),
    setDatabase: (db: any) => { state.db = db },
    defaultSdDataFunc: () => ({}),
    getDatabase: () => state.db,
    getCharacterByIndex: (i: number) => state.db.characters[i],
    setCharacterByIndex: (i: number, c: any) => { state.db.characters[i] = c },
    getCurrentChat: () => state.db.characters[0]?.chats?.[0],
    loadTogglesFromChat: vi.fn(),
    normalizeChat: (c: any) => c,
    newChatModelDefaults: () => ({}),
}))

vi.mock('./storage/chatStorage', () => ({
    ensureChatHydrated: vi.fn(),
}))

vi.mock('./alert', () => ({
    alertAddCharacter: vi.fn(),
    alertConfirm: vi.fn(),
    alertError,
    alertSelect: vi.fn(async () => state.selectChoices.shift() ?? '0'),
    alertStore: { set: vi.fn() },
    alertWait: vi.fn(),
    notifySuccess,
    notifyInfo: vi.fn(),
}))

vi.mock('./characterArchive', () => ({ archiveCharacter: vi.fn() }))
vi.mock('./stores.svelte', () => ({
    claimLoadingOverlay: vi.fn(),
    chatDeselected: { set: vi.fn() },
    MobileGUIStack: { set: vi.fn() },
    OpenRealmStore: { set: vi.fn() },
    selectedCharID: {
        subscribe: (fn: (v: number) => void) => { fn(0); return () => {} },
        set: vi.fn(),
    },
}))
vi.mock('../lang', () => ({
    language: {
        errors: { noData: 'No data' },
        successImport: 'Imported',
        translateContent: 'Translate',
        doNotTranslate: 'No translate',
        includePersonaName: 'Include',
        hidePersonaName: 'Hide',
    },
}))
vi.mock('./util', () => ({
    checkNullish: (v: any) => v === null || v === undefined,
    findCharacterbyId: vi.fn(),
    findCharacterIndexbyId: vi.fn(),
    getUserName: () => 'User',
    selectMultipleFile: vi.fn(),
    selectSingleFile: vi.fn(async () => state.selectedFile),
}))
vi.mock('./globalApi.svelte', () => ({
    AppendableBuffer: class {},
    changeChatTo,
    checkCharOrder: vi.fn(),
    downloadFile,
    getFileSrc: vi.fn(),
    requiresFullEncoderReload: { set: vi.fn() },
}))
vi.mock('./process/inlayScreen', () => ({ updateInlayScreen: (c: any) => c }))
vi.mock('./parser/parser.svelte', () => ({
    parseMarkdownSafe: (s: string) => `<p>${s}</p>`,
}))
vi.mock('./translator/translator', () => ({
    translateHTML,
}))
vi.mock('./process/generationState', () => ({
    abortGeneration: vi.fn(),
    getCharacterGeneration: vi.fn(),
}))
vi.mock('./characterCards', () => ({ importCharacter: vi.fn() }))
vi.mock('./characterPackage', () => ({ importCharacterPackage: vi.fn() }))
vi.mock('./proton/protonImport', () => ({ protonImportDialogOpen: { set: vi.fn() } }))
vi.mock('./pngChunk', () => ({ PngChunk: {} }))

const { exportChat, importChat } = await import('./characters')

describe('characters hardening', () => {
    beforeEach(() => {
        state.db = {
            characters: [{
                chaId: 'char-1',
                name: 'Bot',
                firstMessage: 'Hello',
                alternateGreetings: [],
                chats: [{
                    id: 'chat-1',
                    name: 'Chat 1',
                    fmIndex: -1,
                    message: [{ role: 'char', data: 'hello world' }],
                }],
                chatPage: 0,
            }],
        }
        state.selectedFile = null
        state.selectChoices = []
        state.downloaded = []
        vi.clearAllMocks()
    })

    test('importChat handles .jsonl blank lines, is_user: false bot messages, and undefined chatFolders', async () => {
        const jsonl = [
            '',
            JSON.stringify({ user_name: 'User', character_name: 'Bot' }),
            JSON.stringify({ name: 'Bot', is_user: false, mes: 'Hi {{user}}' }),
            '',
            JSON.stringify({ name: 'User', is_user: true, mes: 'Hey {{char}}' }),
            '',
        ].join('\n')

        state.selectedFile = {
            name: 'chat.jsonl',
            data: new TextEncoder().encode(jsonl),
        }

        await importChat()

        expect(alertError).not.toHaveBeenCalled()
        expect(notifySuccess).toHaveBeenCalled()
        const imported = state.db.characters[0].chats[0]
        expect(imported.folderId).toBeNull()
        expect(imported.message).toEqual([
            { role: 'char', data: 'Hi User' },
            { role: 'user', data: 'Hey Bot' },
        ])
    })

    test('exportChat re-sanitizes htmlChatParse output after translateHTML', async () => {
        // mode '2' (HTML File), doTranslate '0' (yes), anonymous '0' (no)
        state.selectChoices = ['2', '0', '0']
        translateHTML
            .mockResolvedValueOnce('<p>msg</p><script>alert(1)</script>')
            .mockResolvedValueOnce('<p>first</p><style>body{display:none}</style>')

        await exportChat(0)

        expect(translateHTML).toHaveBeenCalled()
        expect(downloadFile).toHaveBeenCalledTimes(1)
        const html = Buffer.from(state.downloaded[0].data as Uint8Array).toString('utf-8')
        expect(html).not.toContain('<script>alert(1)</script>')
        // The outer export template has a single static <style> in <head>; translated message must not inject another <style>
        expect(html.match(/<style>/g)).toHaveLength(1)
    })
})
