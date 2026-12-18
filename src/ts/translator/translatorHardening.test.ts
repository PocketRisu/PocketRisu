// @vitest-environment happy-dom

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const mockDb = {
    translatorType: 'google',
    translator: 'ko',
    translatorInputLanguage: 'en',
    aiModel: 'openai_gpt4',
    combineTranslation: true,
    useExperimentalGoogleTranslator: false,
    hideAllImages: false,
    characters: [] as any[],
    translatorPrompt: '',
}

const processScriptFull = vi.fn(async (_char: unknown, data: string) => ({ data }))

vi.mock('../storage/persistentKv', () => ({
    makeHashedStorageKey: async (prefix: string, text: string) => prefix + text,
    readPersistentJson: async () => null,
    writePersistentJson: async () => {},
    clearPersistentPrefix: async () => {},
    listPersistentKeys: async () => [],
}))
vi.mock('../process/request/request', () => ({ requestChatData: vi.fn() }))
vi.mock('../storage/database.svelte', () => ({
    appVer: '1.19.0',
    getCurrentCharacter: () => ({}),
    getDatabase: () => mockDb,
}))
vi.mock('../globalApi.svelte', () => ({
    globalFetch: vi.fn(),
    aiWatermarkingLawApplies: () => false,
    getFileSrc: async () => '',
}))
vi.mock('../alert', () => ({ notifyError: vi.fn() }))
vi.mock('../process/index.svelte', () => ({
    doingChat: { subscribe: (fn: (v: boolean) => void) => { fn(false); return () => {} } },
}))
vi.mock('../process/generationState', () => ({
    isCharacterGenerating: () => false,
}))
vi.mock('../process/modules', () => ({
    getModuleRegexScripts: () => [],
    moduleUpdate: vi.fn(),
}))
vi.mock('../process/scripts', () => ({
    processScriptFull,
    resetScriptCache: vi.fn(),
}))
vi.mock('../notificationSound', () => ({ playNotificationSound: vi.fn() }))
vi.mock('../parser/parser.svelte', async (importOriginal) => {
    const mod = await importOriginal<typeof import('../parser/parser.svelte')>()
    return {
        ...mod,
        applyMarkdownToNode: vi.fn(),
    }
})

const { translateHTML } = await import('./translator')
const { CustomCSSStore } = await import('../stores.svelte')

describe('translator and CustomCSSStore hardening', () => {
    const origFetch = globalThis.fetch

    beforeEach(() => {
        vi.clearAllMocks()
        document.body.innerHTML = ''
        mockDb.combineTranslation = true
        mockDb.translatorType = 'google'
        mockDb.useExperimentalGoogleTranslator = false
        globalThis.fetch = vi.fn(async (_url: string | URL | Request) => {
            const url = new URL(String(_url))
            const q = url.searchParams.get('q') ?? ''
            return new Response(JSON.stringify([[[q]]]), {
                status: 200,
                headers: { 'Content-Type': 'application/json' },
            })
        }) as unknown as typeof fetch
    })

    afterEach(() => {
        globalThis.fetch = origFetch
        CustomCSSStore.set('')
    })

    it('keeps escaped markup as plain text in combineTranslation single-sentence branch', async () => {
        const out = await translateHTML(
            '<p>&lt;img src=x onerror=alert(1)&gt;</p>',
            false,
            '',
            -1
        )
        const doc = new DOMParser().parseFromString(out, 'text/html')
        expect(doc.querySelector('img')).toBeNull()
        expect(doc.querySelector('p')?.textContent).toBe('<img src=x onerror=alert(1)>')
    })

    it('sanitizes editdisplay script output with trimMarkdown before inserting HTML', async () => {
        processScriptFull.mockResolvedValueOnce({
            data: '<img src=x onerror=alert(1)><span>safe</span>',
        })
        const out = await translateHTML('<p>hello world</p>', false, '', -1)
        const doc = new DOMParser().parseFromString(out, 'text/html')
        expect(doc.querySelector('span')?.textContent).toBe('safe')
        const img = doc.querySelector('img')
        if (img) {
            expect(img.getAttribute('onerror')).toBeNull()
        }
        expect(out.toLowerCase()).not.toContain('onerror')
    })

    it('writes CustomCSSStore via textContent without creating injected elements', () => {
        const payload = '</style><img src=x onerror=alert(1)>body{color:red}'
        CustomCSSStore.set(payload)
        const styleEl = document.querySelector('#customcss')
        expect(styleEl).not.toBeNull()
        expect(styleEl?.textContent).toBe(payload)
        expect(document.querySelector('img')).toBeNull()
    })
})
