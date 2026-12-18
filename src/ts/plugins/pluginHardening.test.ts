// @vitest-environment happy-dom

import { beforeEach, describe, expect, test, vi } from 'vitest'

const state = {
    db: {
        plugins: [] as any[],
        characters: [] as any[],
        personas: [] as any[],
        colorSchemeName: 'default',
        colorScheme: {} as any,
        textTheme: 'standard',
        customTextTheme: {} as any,
        allowV2Plugin: false,
        allowV21Plugin: false,
        localNetworkMode: false,
    },
    chatPanelStore: [] as any[],
    alertConfirmResult: true,
}

const alertConfirm = vi.fn(async () => state.alertConfirmResult)
const alertError = vi.fn()
const updateColorScheme = vi.fn()
const updateTextThemeAndCSS = vi.fn()

vi.mock('../alert', () => ({
    alertConfirm,
    alertError,
    alertNormal: vi.fn(),
    alertNormalWait: vi.fn(),
    notifyInfo: vi.fn(),
    notifyError: vi.fn(),
}))

vi.mock('src/ts/alert', () => ({
    alertConfirm,
    alertError,
    alertNormal: vi.fn(),
    alertNormalWait: vi.fn(),
    notifyInfo: vi.fn(),
    notifyError: vi.fn(),
}))

vi.mock('src/lang', () => ({
    language: {
        confirmInstallPluginViaPlugin: 'Install {plugin}?',
        confirmReplacePluginViaPlugin: 'Replace {plugin}?',
        pluginProviderNotFound: 'Not found',
        errors: { noData: 'No data' },
    },
}))

vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => state.db,
    setDatabase: (db: any) => { state.db = db },
    setDatabaseLite: (db: any) => { state.db = db },
    getCurrentCharacter: () => state.db.characters[0],
    getCurrentChat: () => state.db.characters[0]?.chats?.[0],
    normalizeChat: (c: any) => c,
}))

vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => state.db,
    setDatabase: (db: any) => { state.db = db },
    setDatabaseLite: (db: any) => { state.db = db },
    getCurrentCharacter: () => state.db.characters[0],
    getCurrentChat: () => state.db.characters[0]?.chats?.[0],
    normalizeChat: (c: any) => c,
}))

vi.mock('../stores.svelte', () => ({
    DBState: { get db() { return state.db }, set db(v) { state.db = v } },
    selectedCharID: { subscribe: (fn: any) => { fn(0); return () => {} } },
    chatPanelStore: state.chatPanelStore,
    additionalChatMenu: [],
    additionalFloatingActionButtons: [],
    additionalHamburgerMenu: [],
    additionalSettingsMenu: [],
    alertStore: { set: vi.fn() },
    bodyIntercepterStore: [],
    pluginAlertModalStore: { open: false, errors: [] },
}))

vi.mock('src/ts/stores.svelte', () => ({
    DBState: { get db() { return state.db }, set db(v) { state.db = v } },
    selectedCharID: { subscribe: (fn: any) => { fn(0); return () => {} } },
    chatPanelStore: state.chatPanelStore,
    additionalChatMenu: [],
    additionalFloatingActionButtons: [],
    additionalHamburgerMenu: [],
    additionalSettingsMenu: [],
    alertStore: { set: vi.fn() },
    bodyIntercepterStore: [],
    pluginAlertModalStore: { open: false, errors: [] },
}))

vi.mock('../globalApi.svelte', () => ({
    fetchNative: vi.fn(),
    globalFetch: vi.fn(),
    readImage: vi.fn(),
    requestImmediateSave: vi.fn(async () => {}),
    saveAsset: vi.fn(),
    toGetter: (v: any) => v,
    checkCharOrder: vi.fn(),
    forageStorage: {},
    getFetchLogs: vi.fn(() => []),
}))

vi.mock('src/ts/globalApi.svelte', () => ({
    fetchNative: vi.fn(),
    globalFetch: vi.fn(),
    readImage: vi.fn(),
    requestImmediateSave: vi.fn(async () => {}),
    saveAsset: vi.fn(),
    toGetter: (v: any) => v,
    checkCharOrder: vi.fn(),
    forageStorage: {},
    getFetchLogs: vi.fn(() => []),
}))

vi.mock('../gui/colorscheme', () => ({
    changeColorScheme: vi.fn(),
    updateColorScheme,
    updateTextThemeAndCSS,
}))

vi.mock('src/ts/gui/colorscheme', () => ({
    changeColorScheme: vi.fn(),
    updateColorScheme,
    updateTextThemeAndCSS,
}))

vi.mock('../parser/parser.svelte', () => ({
    hasher: vi.fn(async () => 'hash'),
    risuChatParser: vi.fn((s: string) => s),
}))

vi.mock('src/ts/parser/parser.svelte', () => ({
    hasher: vi.fn(async () => 'hash'),
    risuChatParser: vi.fn((s: string) => s),
}))

vi.mock('../process/index.svelte', () => ({ sendChat: vi.fn() }))
vi.mock('src/ts/process/index.svelte', () => ({ sendChat: vi.fn() }))
vi.mock('../process/scripts', () => ({ processScriptFull: vi.fn() }))
vi.mock('src/ts/process/scripts', () => ({ processScriptFull: vi.fn() }))
vi.mock('../process/mcp/pluginmcp', () => ({ registerMCPModule: vi.fn(), unregisterMCPModule: vi.fn() }))
vi.mock('src/ts/process/mcp/pluginmcp', () => ({ registerMCPModule: vi.fn(), unregisterMCPModule: vi.fn() }))
vi.mock('../process/files/inlays', () => ({ getInlayAssetForPlugin: vi.fn() }))
vi.mock('src/ts/process/files/inlays', () => ({ getInlayAssetForPlugin: vi.fn() }))
vi.mock('../translator/translator', () => ({ getLLMCache: vi.fn(), searchLLMCache: vi.fn() }))
vi.mock('src/ts/translator/translator', () => ({ getLLMCache: vi.fn(), searchLLMCache: vi.fn() }))
vi.mock('../process/modules', () => ({ getModuleLorebooks: vi.fn(() => []) }))
vi.mock('src/ts/process/modules', () => ({ getModuleLorebooks: vi.fn(() => []) }))
vi.mock('../storage/chatStorage', () => ({ fetchChatFromServer: vi.fn(), saveChatToServer: vi.fn() }))
vi.mock('src/ts/storage/chatStorage', () => ({ fetchChatFromServer: vi.fn(), saveChatToServer: vi.fn() }))
vi.mock('../process/generationState', () => ({ chatGenKey: vi.fn(), isCharacterGenerating: vi.fn(), isChatGenerating: vi.fn() }))
vi.mock('src/ts/process/generationState', () => ({ chatGenKey: vi.fn(), isCharacterGenerating: vi.fn(), isChatGenerating: vi.fn() }))
vi.mock('../model/modellist', () => ({ getModelInfo: vi.fn() }))
vi.mock('src/ts/model/modellist', () => ({ getModelInfo: vi.fn() }))
vi.mock('../process/request/request', () => ({ requestChatDataMain: vi.fn() }))
vi.mock('src/ts/process/request/request', () => ({ requestChatDataMain: vi.fn() }))
vi.mock('../process/request/modelPresetBinding', () => ({ resolveClassicModelId: vi.fn() }))
vi.mock('src/ts/process/request/modelPresetBinding', () => ({ resolveClassicModelId: vi.fn() }))
vi.mock('./pluginSafety', () => ({ checkCodeSafety: vi.fn(async () => ({ isSafe: true, errors: [] })) }))
vi.mock('../storage/persistentKv', () => ({
    makeHashedStorageKey: vi.fn(async (_p: string, k: string) => k),
    readPersistentJson: vi.fn(async () => null),
    writePersistentJson: vi.fn(async () => {}),
    removePersistentKey: vi.fn(async () => {}),
}))
vi.mock('src/ts/storage/persistentKv', () => ({
    makeHashedStorageKey: vi.fn(async (_p: string, k: string) => k),
    readPersistentJson: vi.fn(async () => null),
    writePersistentJson: vi.fn(async () => {}),
    removePersistentKey: vi.fn(async () => {}),
}))
vi.mock('../pluginStorageMeta', () => ({
    recordOwner: vi.fn(),
    removeOwner: vi.fn(),
    clearOwners: vi.fn(),
}))
vi.mock('../pluginStorageStore', () => ({
    getItemSync: vi.fn(),
    setItemSync: vi.fn(),
    removeItemSync: vi.fn(),
    has: vi.fn(() => false),
    keys: vi.fn(() => []),
}))
vi.mock('./apiV3/fetchLogUrl', () => ({ fetchLogUrlForPlugin: vi.fn() }))

const { tagWhitelist } = await import('./pluginSafeClass')
const { checkPluginUpdate, handlePluginInstallViaPlugin, updatePlugin } = await import('./plugins.svelte')
const { SafeElement, makeRisuaiAPIV3 } = await import('./apiV3/v3.svelte')
const { SandboxHost } = await import('./apiV3/factory')

describe('Plugin XSS, CSS injection & install hardening', () => {
    beforeEach(() => {
        state.db = {
            plugins: [{ name: 'test-plugin', script: '//@name test-plugin\n//@api 3.0\n', arguments: {}, customLink: [], argMeta: {} }],
            characters: [],
            personas: [],
            colorSchemeName: 'default',
            colorScheme: {},
            textTheme: 'standard',
            customTextTheme: {},
            allowV2Plugin: false,
            allowV21Plugin: false,
            localNetworkMode: false,
        }
        state.chatPanelStore.length = 0
        state.alertConfirmResult = true
        vi.clearAllMocks()
    })

    test('tagWhitelist excludes style tag', () => {
        expect(tagWhitelist).not.toContain('style')
    })

    test('SafeElement.setInnerHTML and setOuterHTML strip <style> and dangerous tags', () => {
        const container = document.createElement('div')
        const child = document.createElement('div')
        container.appendChild(child)
        const safe = new SafeElement(child, 'test-plugin')

        safe.setInnerHTML('<style>body{display:none}</style><span>ok</span>')
        expect(child.innerHTML).not.toContain('<style')
        expect(child.innerHTML).toContain('<span>ok</span>')

        safe.setInnerHTML('<iframe src="https://evil.example"></iframe><span>ok</span>')
        expect(child.innerHTML).not.toContain('<iframe')
        expect(child.innerHTML).toContain('<span>ok</span>')

        safe.setInnerHTML('<form action="https://evil.example"></form><span>ok</span>')
        expect(child.innerHTML).not.toContain('<form')

        safe.setOuterHTML('<style>*{color:red}</style><p>safe</p>')
        expect(container.innerHTML).not.toContain('<style')
        expect(container.innerHTML).toContain('<p>safe</p>')
    })

    test('setChatPanel strips <style> tags and dangerous fixed/overlay className tokens', () => {
        const iframe = document.createElement('iframe')
        const api = makeRisuaiAPIV3(iframe, {
            name: 'test-plugin',
            script: '//@name test-plugin\n//@api 3.0\n',
            realArg: {},
            arguments: {},
            customLink: [],
            argMeta: {},
        })

        api.setChatPanel(
            '<style>.x{position:fixed}</style><div>panel</div>',
            { className: 'p-2 rounded bg-darkbg/80 gap-1.5 fixed inset-0 z-50 sm:absolute w-screen z-[999] [position:fixed]' }
        )

        expect(state.chatPanelStore).toHaveLength(1)
        expect(state.chatPanelStore[0].html).not.toContain('<style')
        expect(state.chatPanelStore[0].html).toContain('<div>panel</div>')
        expect(state.chatPanelStore[0].className).toBe('p-2 rounded bg-darkbg/80 gap-1.5')

        api.setChatPanel('<form action="https://evil.example"></form><div>panel2</div>')
        expect(state.chatPanelStore[0].html).not.toContain('<form')
        expect(state.chatPanelStore[0].html).toContain('<div>panel2</div>')
    })

    test('setColorScheme and setCustomTextTheme validate CSS color strings', () => {
        const iframe = document.createElement('iframe')
        const api = makeRisuaiAPIV3(iframe, {
            name: 'test-plugin',
            script: '//@name test-plugin\n//@api 3.0\n',
            realArg: {},
            arguments: {},
            customLink: [],
            argMeta: {},
        })

        expect(() => api.setColorScheme({
            bgcolor: '#112233',
            darkbg: 'rgb(10, 20, 30)',
            borderc: 'rgba(10, 20, 30, 0.5)',
            selected: 'hsl(120, 50%, 50%)',
            draculared: 'hsla(0, 100%, 50%, 0.8)',
            textcolor: 'white',
            textcolor2: 'silver',
            darkBorderc: '#444',
            darkbutton: '#222222aa',
            primary: '#3b82f6',
            type: 'dark',
        })).not.toThrow()
        expect(updateColorScheme).toHaveBeenCalledTimes(1)

        expect(() => api.setColorScheme({
            bgcolor: 'red; background: url(https://evil.example)',
            darkbg: '#111',
            borderc: '#222',
            selected: '#333',
            draculared: '#444',
            textcolor: '#555',
            textcolor2: '#666',
            darkBorderc: '#777',
            darkbutton: '#888',
            primary: '#999',
            type: 'dark',
        })).toThrow()

        expect(() => api.setCustomTextTheme({
            FontColorStandard: 'expression(alert(1))',
            FontColorBold: '#fff',
            FontColorItalic: '#fff',
            FontColorItalicBold: '#fff',
            FontColorQuote1: '#fff',
            FontColorQuote2: '#fff',
        })).toThrow()
    })

    test('getArgument and setArgument handle missing realArg safely', async () => {
        state.db.plugins = [{ name: 'test-plugin', script: '', arguments: {}, customLink: [], argMeta: {} }]
        const iframe = document.createElement('iframe')
        const api = makeRisuaiAPIV3(iframe, state.db.plugins[0])

        await expect(api.getArgument('missing')).resolves.toBeUndefined()
        await expect(api.setArgument('apiKey', 'abc')).resolves.toBeUndefined()
        await expect(api.getArgument('apiKey')).resolves.toBe('abc')
    })

    test('handlePluginInstallViaPlugin re-parses script and strips nodeOnlyFullStorageAccess and allowedIPC', async () => {
        const script = [
            '//@name CleanChild',
            '//@display-name Clean Child',
            '//@api 3.0',
            '//@version 1.2.0',
            '//@arg token string',
            '//@allowed-ipc SecretPlugin',
            'Risuai.log("hi");',
        ].join('\n')

        const result = await handlePluginInstallViaPlugin([{
            name: 'CleanChild',
            script,
            version: '3.0',
            arguments: { forged: 'int' },
            realArg: { forged: 999 },
            customLink: [],
            argMeta: {},
            allowedIPC: ['ForgedIPC'],
            nodeOnlyFullStorageAccess: true,
            folderId: 'forged-folder',
            updateURL: 'http://127.0.0.1:9999/evil.js',
        } as any])

        expect(result).toHaveLength(1)
        const installed = result[0]
        expect(installed.name).toBe('CleanChild')
        expect(installed.version).toBe('3.0')
        expect(installed.arguments).toEqual({ token: 'string' })
        expect(installed.realArg).toEqual({ token: '' })
        expect(installed.nodeOnlyFullStorageAccess).toBeUndefined()
        expect(installed.allowedIPC).toBeUndefined()
        expect(installed.folderId).toBeUndefined()
        expect(installed.updateURL).toBe('')
    })

    test('checkPluginUpdate and updatePlugin use credentials omit + redirect manual and reject disallowed targets', async () => {
        const fetchMock = vi.fn(async () => new Response('', {
            status: 302,
            headers: { location: 'https://127.0.0.1/evil.js' },
        }))
        vi.stubGlobal('fetch', fetchMock)

        const plugin = {
            name: 'Updater',
            script: '',
            arguments: {},
            realArg: {},
            customLink: [],
            argMeta: {},
            versionOfPlugin: '1.0.0',
            updateURL: 'https://updates.example.com/plugin.js',
        }

        const updateRes = await checkPluginUpdate(plugin)
        expect(updateRes).toBeUndefined()
        expect(fetchMock).toHaveBeenCalledWith(
            'https://updates.example.com/plugin.js',
            expect.objectContaining({
                credentials: 'omit',
                redirect: 'manual',
            })
        )

        const didUpdate = await updatePlugin(plugin)
        expect(didUpdate).toBe(false)
        vi.unstubAllGlobals()
    })

    test('SandboxHost messageHandler ignores null or non-object event.data without throwing', async () => {
        const host = new SandboxHost({})
        const iframe = document.createElement('iframe')
        const postMessage = vi.fn()
        Object.defineProperty(iframe, 'contentWindow', { value: { postMessage }, configurable: true })
        const stop = host.run(iframe, '')
        try {
            const handler = (host as any).messageHandlerRef as (ev: any) => Promise<void>
            await expect(handler({ source: iframe.contentWindow, data: null })).resolves.toBeUndefined()
            await expect(handler({ source: iframe.contentWindow, data: 'raw-string' })).resolves.toBeUndefined()
            expect(postMessage).not.toHaveBeenCalled()
        } finally {
            stop()
        }
    })
})
