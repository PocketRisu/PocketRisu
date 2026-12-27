import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import { writable } from 'svelte/store'
import {
    getCharacterActivityMutationRev,
    getKnownServerStatsEpoch,
    getKnownServerStatsRevision,
    resetCharacterStatsRevisionForTest,
} from 'src/ts/storage/characterStatsRevision.svelte'

const DAY_MS = 86_400_000

const mockState = vi.hoisted(() => ({
    authFetch: vi.fn(),
    db: {
        characters: [] as any[],
        nodeOnlyArchivedCharacters: [] as any[],
        nodeOnlyHiddenCharacterIds: [] as string[],
        nodeOnlyPinnedCharacterIds: [] as string[],
        characterOrder: [] as any[],
        roundIcons: false,
    },
}))

vi.mock('src/ts/stores.svelte', () => ({
    DBState: {
        get db() {
            return mockState.db
        },
    },
    selIdState: { selId: 0 },
    isTouchDevice: writable(false),
    openCharacterManager: writable(true),
    folderSettingsTarget: writable(null),
    selectedCharID: writable(0),
    settingsOpen: writable(false),
    SettingsMenuIndex: writable(0),
    AccessibilitySubmenuIndex: writable(0),
    MobileGUI: writable(false),
    MobileGUIStack: writable(0),
}))

vi.mock('src/ts/storage/database.svelte', () => ({
    folderDisplayMode: () => 'default',
    normalizeChat: (chat: any) => chat,
}))

vi.mock('src/ts/globalApi.svelte', () => ({
    checkCharOrder: vi.fn(),
    saveAsset: vi.fn(),
    forageStorage: {
        authFetch: (...args: any[]) => mockState.authFetch(...args),
    },
}))

vi.mock('src/ts/characters', () => ({
    addCharacter: vi.fn(),
    changeChar: vi.fn(),
    getCharImage: vi.fn(async () => ''),
    removeChar: vi.fn(),
}))

vi.mock('src/ts/characterCards', () => ({
    exportChar: vi.fn(),
}))

vi.mock('src/ts/characterArchive', () => ({
    activateCharacter: vi.fn(),
    archiveCharacter: vi.fn(),
    archiveCharacters: vi.fn(),
    deleteTrashedCharacter: vi.fn(),
    promptActivateCharacter: vi.fn(),
    restoreTrashedCharacter: vi.fn(),
    trashDeactivatedCharacter: vi.fn(),
}))

vi.mock('src/ts/alert', () => ({
    alertConfirm: vi.fn(async () => false),
    alertError: vi.fn(),
    alertInput: vi.fn(async () => ''),
    alertSelect: vi.fn(async () => '0'),
    notifySuccess: vi.fn(),
    notifyError: vi.fn(),
    waitAlert: vi.fn(async () => {}),
}))

vi.mock('src/ts/util', () => ({
    findCharacterIndexbyId: vi.fn(() => -1),
    makeAgoText: vi.fn((ts: number) => `ago:${ts}`),
    sortableOptions: {},
}))

vi.mock('src/lang', () => ({
    language: new Proxy({}, {
        get: (_target, key) => Object.assign((...args: any[]) => `${String(key)}(${args.join(',')})`, {
            toString: () => String(key),
        }),
    }),
}))

import CharacterManager from './CharacterManager.svelte'
import { NodeStorage } from 'src/ts/storage/nodeStorage'

function makeJsonResponse(body: unknown, headers: Record<string, string> = {}, status = 200): Response {
    return new Response(JSON.stringify(body), {
        status,
        headers: { 'content-type': 'application/json', ...headers },
    })
}

function makeDeferred<T>() {
    let resolve!: (value: T) => void
    let reject!: (reason?: unknown) => void
    const promise = new Promise<T>((res, rej) => {
        resolve = res
        reject = rej
    })
    return { promise, resolve, reject }
}

function createTestNodeStorage(fetchMock: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>) {
    const storage = new NodeStorage(fetchMock)
    storage.authChecked = true
    ;(storage as any).cachedJwt = { token: 'test-token', expiresAt: Date.now() + 300_000 }
    vi.spyOn(storage as any, 'initSession').mockResolvedValue(undefined)
    return storage
}

async function flushUi(rounds = 6) {
    for (let i = 0; i < rounds; i++) {
        await tick()
        await new Promise((r) => setTimeout(r, 0))
    }
}

function selectUnusedFilter(target: HTMLElement, days: '0' | '30' | '60') {
    const selects = [...target.querySelectorAll<HTMLSelectElement>('select')]
    const unusedSelect = selects.find((sel) => [...sel.options].some((o) => o.value === '60'))
    expect(unusedSelect).toBeDefined()
    unusedSelect!.value = days
    unusedSelect!.dispatchEvent(new Event('change', { bubbles: true }))
}

function visibleRowTexts(target: HTMLElement): string[] {
    return [...target.querySelectorAll<HTMLElement>('[data-order-key]')]
        .filter((el) => !el.classList.contains('hidden'))
        .map((el) => el.textContent ?? '')
}

let component: ReturnType<typeof mount> | undefined

beforeEach(() => {
    resetCharacterStatsRevisionForTest()
    mockState.authFetch.mockReset()
})

afterEach(async () => {
    if (component) await unmount(component)
    component = undefined
    document.body.replaceChildren()
    vi.restoreAllMocks()
})

describe('CharacterManager delayed activity response + same-session save', () => {
    test('discards a delayed 65d-old ?view=activity response after a same-session chat save (HTTP 200) and immediately excludes the character from 30d & 60d unused filters without remounting', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-65d',
                    name: 'Delayed Active Character',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
                {
                    chaId: 'char-90d',
                    name: 'Truly Stale Character',
                    image: '',
                    chats: [{ id: 'chat-1', _stub: true }],
                    lastInteraction: now - 90 * DAY_MS,
                    creation_date: now - 90 * DAY_MS,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-65d', 'char-90d'],
            roundIcons: false,
        }

        const delayedFirst = makeDeferred<Response>()
        let activityCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                if (activityCalls === 1) {
                    // Delayed pre-save response (does NOT reject even if aborted, to test both seq & revision guards).
                    return delayedFirst.promise
                }
                return Promise.resolve(makeJsonResponse({
                    view: 'activity',
                    revision: 5,
                    characters: [
                        { chaId: 'char-65d', archivedAt: null, recentActivity: now },
                        { chaId: 'char-90d', archivedAt: null, recentActivity: now - 90 * DAY_MS },
                    ],
                }, { 'x-character-stats-revision': '5' }))
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        // Mount CharacterManager (inline=true simulates mobile kept mounted; same logic for desktop overlay).
        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()

        expect(activityCalls).toBe(1)

        // Same session saves today's message for char-65d through NodeStorage (HTTP 200).
        const saveStorage = createTestNodeStorage(async (input) => {
            expect(String(input)).toContain('/api/chat-content/char-65d/0')
            return makeJsonResponse({ success: true }, { 'x-character-stats-revision': '5' })
        })
        const saveOutcome = await saveStorage.saveChatContentDelta(
            'char-65d',
            0,
            'chat-0',
            { id: 'chat-0', message: [{ role: 'user', data: 'hello today', time: now }] },
            null,
        )
        expect(saveOutcome).toBe('ok')
        expect(getCharacterActivityMutationRev()).toBe(1)
        expect(getKnownServerStatsRevision()).toBe(5)

        // Release the delayed pre-save ?view=activity response (65d old, revision 4).
        delayedFirst.resolve(makeJsonResponse({
            view: 'activity',
            revision: 4,
            characters: [
                { chaId: 'char-65d', archivedAt: null, recentActivity: sixtyFiveDaysAgo },
                { chaId: 'char-90d', archivedAt: null, recentActivity: now - 90 * DAY_MS },
            ],
        }, { 'x-character-stats-revision': '4' }))

        await flushUi()

        // A second ?view=activity must have been fetched automatically without remounting.
        expect(activityCalls).toBe(2)

        // Check 30d unused filter: char-65d MUST NOT be visible, while char-90d remains visible.
        selectUnusedFilter(target, '30')
        await flushUi()
        expect(target.textContent).toContain('unusedSummary(1,0,0)')
        expect(visibleRowTexts(target).join(' ')).not.toContain('Delayed Active Character')
        expect(visibleRowTexts(target).join(' ')).toContain('Truly Stale Character')

        // Check 60d unused filter: char-65d MUST NOT be visible, while char-90d remains visible.
        selectUnusedFilter(target, '60')
        await flushUi()
        expect(target.textContent).toContain('unusedSummary(1,0,0)')
        expect(visibleRowTexts(target).join(' ')).not.toContain('Delayed Active Character')
        expect(visibleRowTexts(target).join(' ')).toContain('Truly Stale Character')
    })

    test('refetches and removes a 65d-old character from 30d & 60d unused filters when saved AFTER initial activity load already finished', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-65d',
                    name: 'Reawakened Character',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-65d'],
            roundIcons: false,
        }

        let activityCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                if (activityCalls === 1) {
                    return Promise.resolve(makeJsonResponse({
                        view: 'activity',
                        revision: 2,
                        characters: [{ chaId: 'char-65d', archivedAt: null, recentActivity: sixtyFiveDaysAgo }],
                    }, { 'x-character-stats-revision': '2' }))
                }
                return Promise.resolve(makeJsonResponse({
                    view: 'activity',
                    revision: 3,
                    characters: [{ chaId: 'char-65d', archivedAt: null, recentActivity: now }],
                }, { 'x-character-stats-revision': '3' }))
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: false } })
        await flushUi()

        selectUnusedFilter(target, '60')
        await flushUi()
        expect(target.textContent).toContain('unusedSummary(1,0,0)')
        expect(visibleRowTexts(target).join(' ')).toContain('Reawakened Character')

        // Save a new message while manager remains mounted.
        const saveStorage = createTestNodeStorage(async () =>
            makeJsonResponse({ success: true }, { 'x-character-stats-revision': '3' }),
        )
        await saveStorage.saveChatContent('char-65d', 0, 'chat-0', {
            id: 'chat-0',
            message: [{ role: 'user', data: 'back now', time: now }],
        })
        await flushUi()

        expect(activityCalls).toBe(2)
        expect(target.textContent).toContain('unusedSummary(0,0,0)')
        expect(visibleRowTexts(target).join(' ')).not.toContain('Reawakened Character')
    })

    test('stops retrying after persistent stale server revisions and transitions to error state without infinite looping', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-stale-loop',
                    name: 'Persistent Stale Target',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-stale-loop'],
            roundIcons: false,
        }

        // Pre-seed knownServerRev = 10 from an earlier save in the same session.
        const saveStorage = createTestNodeStorage(async () =>
            makeJsonResponse({ success: true }, { 'x-character-stats-revision': '10' }),
        )
        await saveStorage.saveChatContent('char-stale-loop', 0, 'chat-0', {
            id: 'chat-0',
            message: [{ role: 'user', data: 'saved at rev 10', time: now }],
        })
        expect(getKnownServerStatsRevision()).toBe(10)

        let activityCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                // Always returns stale revision 9 (< knownServerRev 10).
                return Promise.resolve(makeJsonResponse({
                    view: 'activity',
                    revision: 9,
                    characters: [{ chaId: 'char-stale-loop', archivedAt: null, recentActivity: sixtyFiveDaysAgo }],
                }, { 'x-character-stats-revision': '9' }))
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi(12)

        // Initial attempt + 5 stale retries = 6 total calls, then fails closed to error UI (never accepts stale data).
        expect(activityCalls).toBe(6)
        expect(target.textContent).toContain('activityStatsLoadFailed')
    })

    test('NodeStorage increments revision only on activity-affecting 2xx writes (never on GETs or non-character patches)', async () => {
        let rev = 10
        const storage = createTestNodeStorage(async (input, init) => {
            const url = String(input)
            const method = (init?.method ?? 'GET').toUpperCase()
            if (url === '/api/list' || (url.startsWith('/api/chat-content/') && method === 'GET')) {
                return makeJsonResponse({ success: true, content: [] })
            }
            rev += 1
            return makeJsonResponse({ success: true, etag: `etag-${rev}` }, { 'x-character-stats-revision': String(rev) })
        })

        expect(getCharacterActivityMutationRev()).toBe(0)

        // GET /api/list must NOT bump revision.
        await storage.keys('')
        expect(getCharacterActivityMutationRev()).toBe(0)

        // Non-character /api/patch must NOT bump revision.
        await storage.patchItem('database/database.bin', {
            patch: [{ op: 'replace', path: '/temperature', value: 0.7 }],
            expectedHash: 'h1',
        })
        expect(getCharacterActivityMutationRev()).toBe(0)

        // Character /api/patch MUST bump revision and capture header.
        await storage.patchItem('database/database.bin', {
            patch: [{ op: 'replace', path: '/characters/0/lastInteraction', value: 123 }],
            expectedHash: 'h2',
        })
        expect(getCharacterActivityMutationRev()).toBe(1)
        expect(getKnownServerStatsRevision()).toBe(12)

        // Non-activity setItem/removeItem (e.g. draft key) must NOT bump revision.
        await storage.setItem('drafts/foo', new Uint8Array([1]))
        await storage.removeItem('drafts/foo')
        expect(getCharacterActivityMutationRev()).toBe(1)

        // Coldstorage setItem & removeItem MUST bump revision.
        await storage.setItem('coldstorage/abc', new Uint8Array([1]))
        expect(getCharacterActivityMutationRev()).toBe(2)
        await storage.removeItem('coldstorage/abc')
        expect(getCharacterActivityMutationRev()).toBe(3)
    })

    test('clears stale activityById when post-save refresh fails (HTTP 503) so a 65d character is never left in the 60d unused filter', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-65d-503',
                    name: 'Refresh Failure Target',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-65d-503'],
            roundIcons: false,
        }

        let activityCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                if (activityCalls === 1) {
                    return Promise.resolve(makeJsonResponse({
                        view: 'activity',
                        epoch: 'epoch-live-1',
                        revision: 4,
                        characters: [{ chaId: 'char-65d-503', archivedAt: null, recentActivity: sixtyFiveDaysAgo }],
                    }, {
                        'x-character-stats-epoch': 'epoch-live-1',
                        'x-character-stats-revision': '4',
                    }))
                }
                return Promise.resolve(makeJsonResponse({ error: 'unavailable' }, {}, 503))
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()

        selectUnusedFilter(target, '60')
        await flushUi()
        expect(target.textContent).toContain('unusedSummary(1,0,0)')
        expect(visibleRowTexts(target).join(' ')).toContain('Refresh Failure Target')

        // Same-session chat save succeeds (HTTP 200), then the triggered refresh returns HTTP 503.
        const saveStorage = createTestNodeStorage(async () =>
            makeJsonResponse({ success: true }, {
                'x-character-stats-epoch': 'epoch-live-1',
                'x-character-stats-revision': '5',
            }),
        )
        await saveStorage.saveChatContent('char-65d-503', 0, 'chat-0', {
            id: 'chat-0',
            message: [{ role: 'user', data: 'saved just now', time: now }],
        })
        await flushUi()

        expect(activityCalls).toBe(2)
        // Stale pre-save activityById MUST be cleared (fail closed), removing the character from the 60d unused filter.
        expect(target.textContent).toContain('unusedSummary(0,0,0)')
        expect(visibleRowTexts(target).join(' ')).not.toContain('Refresh Failure Target')
        expect(target.textContent).toContain('activityStatsLoadFailed')
        expect(target.textContent).toContain('statsRetry')

        // User MUST still be able to clear the active unused filter back to normal browsing without another GET succeeding.
        const clearFilterBtn = [...target.querySelectorAll<HTMLButtonElement>('button')]
            .find((btn) => (btn.textContent ?? '').includes('unusedDaysOption(60)'))
        expect(clearFilterBtn).toBeDefined()
        expect(clearFilterBtn!.disabled).toBe(false)
        clearFilterBtn!.click()
        await flushUi()

        expect(activityCalls).toBe(2)
        expect(target.textContent).not.toContain('unusedSummary(')
        expect(visibleRowTexts(target).join(' ')).toContain('Refresh Failure Target')
        expect(target.textContent).toContain('activityStatsLoadFailed')
        const remainingClearBtn = [...target.querySelectorAll<HTMLButtonElement>('button')]
            .find((btn) => (btn.textContent ?? '').includes('unusedDaysOption(60)'))
        expect(remainingClearBtn).toBeUndefined()
    })

    test('recovers cleanly on a single fetch when a server restart resets revision to 1 under a new x-character-stats-epoch', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-restarted-active',
                    name: 'Fresh After Restart',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
                {
                    chaId: 'char-restarted-stale',
                    name: 'Still Stale After Restart',
                    image: '',
                    chats: [{ id: 'chat-1', _stub: true }],
                    lastInteraction: now - 90 * DAY_MS,
                    creation_date: now - 90 * DAY_MS,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-restarted-active', 'char-restarted-stale'],
            roundIcons: false,
        }

        // Pre-seed an open tab that previously saved at revision 50 before the server restarted.
        const preRestartStorage = createTestNodeStorage(async () =>
            makeJsonResponse({ success: true }, {
                'x-character-stats-epoch': 'epoch-before-restart',
                'x-character-stats-revision': '50',
            }),
        )
        await preRestartStorage.saveChatContent('char-restarted-active', 0, 'chat-0', {
            id: 'chat-0',
            message: [{ role: 'user', data: 'before restart', time: now }],
        })
        expect(getKnownServerStatsEpoch()).toBe('epoch-before-restart')
        expect(getKnownServerStatsRevision()).toBe(50)

        let activityCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                // Restarted server emits a new boot epoch with revision reset to 1.
                return Promise.resolve(makeJsonResponse({
                    view: 'activity',
                    epoch: 'epoch-after-restart',
                    revision: 1,
                    characters: [
                        { chaId: 'char-restarted-active', archivedAt: null, recentActivity: now },
                        { chaId: 'char-restarted-stale', archivedAt: null, recentActivity: now - 90 * DAY_MS },
                    ],
                }, {
                    'x-character-stats-epoch': 'epoch-after-restart',
                    'x-character-stats-revision': '1',
                }))
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()

        expect(activityCalls).toBe(1)
        expect(getKnownServerStatsEpoch()).toBe('epoch-after-restart')
        expect(getKnownServerStatsRevision()).toBe(1)

        selectUnusedFilter(target, '60')
        await flushUi()
        expect(target.textContent).toContain('unusedSummary(1,0,0)')
        expect(visibleRowTexts(target).join(' ')).not.toContain('Fresh After Restart')
        expect(visibleRowTexts(target).join(' ')).toContain('Still Stale After Restart')
    })

    test('checks ?view=revision on window focus / visibilitychange, discards stale 65d activity after an external write, and skips redundant refetches when revision is unchanged', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-ext-65d',
                    name: 'Externally Updated Char',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-ext-65d'],
            roundIcons: false,
        }

        let serverRev = 3
        let activityCalls = 0
        let revisionCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=revision') {
                revisionCalls += 1
                return Promise.resolve(makeJsonResponse({
                    view: 'revision',
                    epoch: 'epoch-ext',
                    revision: serverRev,
                }, {
                    'x-character-stats-epoch': 'epoch-ext',
                    'x-character-stats-revision': String(serverRev),
                }))
            }
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                const recentActivity = serverRev >= 4 ? now : sixtyFiveDaysAgo
                return Promise.resolve(makeJsonResponse({
                    view: 'activity',
                    epoch: 'epoch-ext',
                    revision: serverRev,
                    characters: [{ chaId: 'char-ext-65d', archivedAt: null, recentActivity }],
                }, {
                    'x-character-stats-epoch': 'epoch-ext',
                    'x-character-stats-revision': String(serverRev),
                }))
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()

        selectUnusedFilter(target, '60')
        await flushUi()
        expect(activityCalls).toBe(1)
        expect(target.textContent).toContain('unusedSummary(1,0,0)')
        expect(visibleRowTexts(target).join(' ')).toContain('Externally Updated Char')

        // Focus with unchanged server revision MUST NOT trigger a redundant ?view=activity fetch.
        window.dispatchEvent(new Event('focus'))
        await flushUi()
        expect(revisionCalls).toBe(1)
        expect(activityCalls).toBe(1)

        // External write bumps server revision directly (client mutationRev remains 0).
        serverRev = 4
        Object.defineProperty(document, 'visibilityState', { value: 'visible', configurable: true })
        document.dispatchEvent(new Event('visibilitychange'))
        await flushUi()

        expect(revisionCalls).toBe(2)
        expect(activityCalls).toBe(2)
        expect(getCharacterActivityMutationRev()).toBe(0)
        expect(target.textContent).toContain('unusedSummary(0,0,0)')
        expect(visibleRowTexts(target).join(' ')).not.toContain('Externally Updated Char')
    })

    test('aborts an in-flight delayed 65d activity fetch when ?view=revision on focus reveals a newer external write, and deduplicates overlapping revision checks', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-ext-inflight',
                    name: 'In-Flight External Char',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-ext-inflight'],
            roundIcons: false,
        }

        const delayedActivity = makeDeferred<Response>()
        const delayedRevision = makeDeferred<Response>()
        let activityCalls = 0
        let revisionCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                if (activityCalls === 1) return delayedActivity.promise
                return Promise.resolve(makeJsonResponse({
                    view: 'activity',
                    epoch: 'epoch-inflight',
                    revision: 8,
                    characters: [{ chaId: 'char-ext-inflight', archivedAt: null, recentActivity: now }],
                }, {
                    'x-character-stats-epoch': 'epoch-inflight',
                    'x-character-stats-revision': '8',
                }))
            }
            if (url === '/api/db/stats/characters?view=revision') {
                revisionCalls += 1
                return delayedRevision.promise
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()

        expect(activityCalls).toBe(1)

        // Dispatch both visibilitychange and focus concurrently: revision check must dedupe to 1 call.
        Object.defineProperty(document, 'visibilityState', { value: 'visible', configurable: true })
        document.dispatchEvent(new Event('visibilitychange'))
        window.dispatchEvent(new Event('focus'))
        expect(revisionCalls).toBe(1)

        delayedRevision.resolve(makeJsonResponse({
            view: 'revision',
            epoch: 'epoch-inflight',
            revision: 8,
        }, {
            'x-character-stats-epoch': 'epoch-inflight',
            'x-character-stats-revision': '8',
        }))
        await flushUi()

        // Release the delayed stale 65d response after the fresh revision=8 fetch already completed.
        delayedActivity.resolve(makeJsonResponse({
            view: 'activity',
            epoch: 'epoch-inflight',
            revision: 7,
            characters: [{ chaId: 'char-ext-inflight', archivedAt: null, recentActivity: sixtyFiveDaysAgo }],
        }, {
            'x-character-stats-epoch': 'epoch-inflight',
            'x-character-stats-revision': '7',
        }))
        await flushUi()

        expect(activityCalls).toBe(2)
        selectUnusedFilter(target, '60')
        await flushUi()
        expect(target.textContent).toContain('unusedSummary(0,0,0)')
        expect(visibleRowTexts(target).join(' ')).not.toContain('In-Flight External Char')
    })

    test.each(['headers', 'body'])('releases a stalled revision check waiting for %s and runs one queued check', async (stage) => {
        const now = Date.now()
        const old = now - 65 * DAY_MS
        mockState.db = {
            characters: [{ chaId: 'idle', name: 'Idle', image: '', chats: [], lastInteraction: old }],
            nodeOnlyArchivedCharacters: [], nodeOnlyHiddenCharacterIds: [], nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['idle'], roundIcons: false,
        }
        const stalled = makeDeferred<Response>()
        const signals: AbortSignal[] = []
        let activityCalls = 0
        mockState.authFetch.mockImplementation(async (url: string, init: RequestInit) => {
            if (url.endsWith('view=activity')) {
                activityCalls++
                return makeJsonResponse({
                    view: 'activity', epoch: 'boot', revision: activityCalls,
                    characters: [{ chaId: 'idle', archivedAt: null, recentActivity: activityCalls === 1 ? old : now }],
                })
            }
            signals.push(init.signal!)
            if (signals.length > 1) return makeJsonResponse({ view: 'revision', epoch: 'boot', revision: 2 })
            // Model a transport that ignores abort even after sending headers.
            if (stage === 'headers') return stalled.promise
            return { ok: true, json: async () => (await stalled.promise).json() }
        })
        const target = document.body.appendChild(document.createElement('div'))
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()
        selectUnusedFilter(target, '60')
        await flushUi()
        expect(visibleRowTexts(target).join(' ')).toContain('Idle')

        vi.useFakeTimers()
        try {
            window.dispatchEvent(new Event('focus'))
            await vi.advanceTimersByTimeAsync(100)
            window.dispatchEvent(new Event('focus'))
            window.dispatchEvent(new Event('focus'))
            expect(signals).toHaveLength(1)
            await vi.advanceTimersByTimeAsync(10_000)
            expect(signals[0].aborted).toBe(true)
            expect(signals).toHaveLength(2)
            expect(activityCalls).toBe(2)
            stalled.resolve(makeJsonResponse({ view: 'revision', epoch: 'obsolete', revision: 99 }))
            await vi.advanceTimersByTimeAsync(20_000)
            expect(signals).toHaveLength(2)
            expect(getKnownServerStatsEpoch()).toBe('boot')
            expect(getKnownServerStatsRevision()).toBe(2)
            expect(visibleRowTexts(target).join(' ')).not.toContain('Idle')
        } finally {
            vi.useRealTimers()
        }
    })

    test('coalesces local asset and remote writes while sorting by size and ignores failed writes', async () => {
        mockState.db = {
            characters: [{ chaId: 'owner', name: 'Owner', image: 'assets/owner.png', chats: [] }],
            nodeOnlyArchivedCharacters: [], nodeOnlyHiddenCharacterIds: [], nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['owner'], roundIcons: false,
        }
        let revision = 1
        let activityCalls = 0
        let sizeCalls = 0
        mockState.authFetch.mockImplementation(async (url: string) => {
            const view = url.endsWith('view=size') ? 'size' : 'activity'
            if (view === 'size') sizeCalls++
            else activityCalls++
            return makeJsonResponse({
                view, epoch: 'boot', revision, estimated: true,
                characters: [{ chaId: 'owner', archivedAt: null, recentActivity: 0, totalBytes: revision * 1024 }],
            })
        })
        let fail = false
        const storage = createTestNodeStorage(async () => {
            if (fail) return makeJsonResponse({ error: 'failed' }, {}, 400)
            return makeJsonResponse({ success: true }, {
                'x-character-stats-revision': String(++revision), 'x-character-stats-epoch': 'boot',
            })
        })
        const target = document.body.appendChild(document.createElement('div'))
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()
        const bytes = new Uint8Array([1])
        await storage.setItem('assets/owner.png', bytes)
        await flushUi()
        expect(getKnownServerStatsRevision()).toBe(revision)
        expect(getCharacterActivityMutationRev()).toBe(0)
        expect(activityCalls).toBe(1)
        expect(sizeCalls).toBe(0)

        target.querySelector<HTMLElement>('[role="combobox"]')!.click()
        await flushUi()
        const option = [...document.querySelectorAll<HTMLElement>('[role="option"]')]
            .find(el => el.textContent?.includes('sortByEstimatedSize'))
        option!.click()
        await flushUi()
        expect(sizeCalls).toBe(1)
        const activityBefore = activityCalls

        vi.useFakeTimers()
        try {
            fail = true
            await expect(storage.setItem('assets/owner.png', bytes)).rejects.toBeDefined()
            await vi.advanceTimersByTimeAsync(500)
            expect(sizeCalls).toBe(1)
            fail = false
            for (const key of ['assets/owner.png', 'remotes/owner.local.bin', 'assets/owner.png']) {
                await storage.setItem(key, bytes)
                await vi.advanceTimersByTimeAsync(40)
            }
            expect(sizeCalls).toBe(1)
            expect(activityCalls).toBe(activityBefore)
            await vi.advanceTimersByTimeAsync(500)
            expect(sizeCalls).toBe(2)
            expect(getKnownServerStatsRevision()).toBe(revision)
            for (const key of ['remotes/owner.local.bin', 'assets/owner.png']) {
                const before = sizeCalls
                await storage.setItem(key, bytes)
                await vi.advanceTimersByTimeAsync(500)
                expect(sizeCalls).toBe(before + 1)
                expect(getKnownServerStatsRevision()).toBe(revision)
            }
        } finally {
            vi.useRealTimers()
        }
    })

    test('fails silently when ?view=revision errors or returns an unsupported payload without clearing loaded stats', async () => {
        const now = Date.now()
        const ninetyDaysAgo = now - 90 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-rev-silent',
                    name: 'Stable Char',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: ninetyDaysAgo,
                    creation_date: ninetyDaysAgo,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-rev-silent'],
            roundIcons: false,
        }

        let activityCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                return Promise.resolve(makeJsonResponse({
                    view: 'activity',
                    epoch: 'epoch-silent',
                    revision: 2,
                    characters: [{ chaId: 'char-rev-silent', archivedAt: null, recentActivity: ninetyDaysAgo }],
                }))
            }
            if (url === '/api/db/stats/characters?view=revision') {
                return Promise.resolve(makeJsonResponse({ error: 'not found' }, {}, 404))
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()

        selectUnusedFilter(target, '60')
        await flushUi()
        expect(visibleRowTexts(target).join(' ')).toContain('Stable Char')

        window.dispatchEvent(new Event('focus'))
        await flushUi()

        expect(activityCalls).toBe(1)
        expect(target.textContent).not.toContain('activityStatsLoadFailed')
        expect(visibleRowTexts(target).join(' ')).toContain('Stable Char')
    })

    test('schedules a follow-up revision probe when focus arrives during a pending probe and never rolls back a newer server epoch', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-overlap-probe',
                    name: 'Overlapping Probe Char',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-overlap-probe'],
            roundIcons: false,
        }

        const firstProbe = makeDeferred<Response>()
        const staleEpochProbe = makeDeferred<Response>()
        let revisionCalls = 0
        let activityCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                if (activityCalls === 1) {
                    return Promise.resolve(makeJsonResponse({
                        view: 'activity',
                        epoch: 'epoch-A',
                        revision: 3,
                        characters: [{ chaId: 'char-overlap-probe', archivedAt: null, recentActivity: sixtyFiveDaysAgo }],
                    }, { 'x-character-stats-epoch': 'epoch-A', 'x-character-stats-revision': '3' }))
                }
                if (activityCalls === 2) {
                    return Promise.resolve(makeJsonResponse({
                        view: 'activity',
                        epoch: 'epoch-A',
                        revision: 4,
                        characters: [{ chaId: 'char-overlap-probe', archivedAt: null, recentActivity: now }],
                    }, { 'x-character-stats-epoch': 'epoch-A', 'x-character-stats-revision': '4' }))
                }
                return Promise.resolve(makeJsonResponse({
                    view: 'activity',
                    epoch: 'epoch-B',
                    revision: 1,
                    characters: [{ chaId: 'char-overlap-probe', archivedAt: null, recentActivity: now }],
                }, { 'x-character-stats-epoch': 'epoch-B', 'x-character-stats-revision': '1' }))
            }
            if (url === '/api/db/stats/characters?view=revision') {
                revisionCalls += 1
                if (revisionCalls === 1) return firstProbe.promise
                if (revisionCalls === 2) {
                    return Promise.resolve(makeJsonResponse({
                        view: 'revision',
                        epoch: 'epoch-A',
                        revision: 4,
                    }, { 'x-character-stats-epoch': 'epoch-A', 'x-character-stats-revision': '4' }))
                }
                return staleEpochProbe.promise
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()

        selectUnusedFilter(target, '60')
        await flushUi()
        expect(visibleRowTexts(target).join(' ')).toContain('Overlapping Probe Char')

        // Start first focus probe (captures stale rev 3).
        window.dispatchEvent(new Event('focus'))
        await flushUi()
        expect(revisionCalls).toBe(1)

        // While first probe is still pending, an external write lands and user focuses again in a new turn.
        window.dispatchEvent(new Event('focus'))
        await flushUi()

        // First probe finishes with rev 3 -> must immediately fire queued follow-up probe which sees rev 4!
        firstProbe.resolve(makeJsonResponse({
            view: 'revision',
            epoch: 'epoch-A',
            revision: 3,
        }, { 'x-character-stats-epoch': 'epoch-A', 'x-character-stats-revision': '3' }))
        await flushUi()

        expect(revisionCalls).toBe(2)
        expect(activityCalls).toBe(2)
        expect(visibleRowTexts(target).join(' ')).not.toContain('Overlapping Probe Char')

        // Start a 3rd probe from epoch-A, then a local save lands on restarted server epoch-B before probe resolves.
        window.dispatchEvent(new Event('focus'))
        await flushUi()
        expect(revisionCalls).toBe(3)

        const saveStorage = createTestNodeStorage(async () =>
            makeJsonResponse({ success: true }, {
                'x-character-stats-epoch': 'epoch-B',
                'x-character-stats-revision': '1',
            }),
        )
        await saveStorage.saveChatContent('char-overlap-probe', 0, 'chat-0', {
            id: 'chat-0',
            message: [{ role: 'user', data: 'after restart', time: now }],
        })
        expect(getKnownServerStatsEpoch()).toBe('epoch-B')
        expect(getKnownServerStatsRevision()).toBe(1)

        // Late epoch-A probe resolves -> MUST NOT roll back epoch-B to epoch-A!
        staleEpochProbe.resolve(makeJsonResponse({
            view: 'revision',
            epoch: 'epoch-A',
            revision: 4,
        }, { 'x-character-stats-epoch': 'epoch-A', 'x-character-stats-revision': '4' }))
        await flushUi()

        expect(getKnownServerStatsEpoch()).toBe('epoch-B')
    })

    test('does not redundantly refetch when initial activity is pending during an unchanged focus probe or when concurrent activity & size both return the same newer revision', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-no-redundant',
                    name: 'No Redundant Refetch',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-no-redundant'],
            roundIcons: false,
        }

        const initialActivity = makeDeferred<Response>()
        const initialSize = makeDeferred<Response>()
        let activityCalls = 0
        let sizeCalls = 0
        let revisionCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                return initialActivity.promise
            }
            if (url === '/api/db/stats/characters?view=size') {
                sizeCalls += 1
                return initialSize.promise
            }
            if (url === '/api/db/stats/characters?view=revision') {
                revisionCalls += 1
                return Promise.resolve(makeJsonResponse({
                    view: 'revision',
                    epoch: 'epoch-same',
                    revision: 4,
                }, { 'x-character-stats-epoch': 'epoch-same', 'x-character-stats-revision': '4' }))
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()

        // Switch sort to 'size' via ShSelect combobox while initial activity is still in flight so both run concurrently.
        const comboboxes = [...target.querySelectorAll<HTMLElement>('[role="combobox"]')]
        expect(comboboxes.length).toBeGreaterThan(0)
        comboboxes[0].click()
        await flushUi()
        const sizeOption = [...document.querySelectorAll<HTMLElement>('[role="option"]')]
            .find((el) => (el.textContent ?? '').includes('sortByEstimatedSize'))
        expect(sizeOption).toBeDefined()
        sizeOption!.click()
        await flushUi()

        expect(activityCalls).toBe(1)
        expect(sizeCalls).toBe(1)

        // Focus fires while both are pending with unknown baseline -> revision probe reports rev 4.
        window.dispatchEvent(new Event('focus'))
        await flushUi()
        expect(revisionCalls).toBe(1)
        expect(activityCalls).toBe(1)
        expect(sizeCalls).toBe(1)

        // Both concurrent responses return rev 4 -> both accepted cleanly with ZERO redundant refetches!
        initialActivity.resolve(makeJsonResponse({
            view: 'activity',
            epoch: 'epoch-same',
            revision: 4,
            characters: [{ chaId: 'char-no-redundant', archivedAt: null, recentActivity: sixtyFiveDaysAgo }],
        }, { 'x-character-stats-epoch': 'epoch-same', 'x-character-stats-revision': '4' }))
        await flushUi()

        initialSize.resolve(makeJsonResponse({
            view: 'size',
            estimated: true,
            epoch: 'epoch-same',
            revision: 4,
            characters: [{ chaId: 'char-no-redundant', archivedAt: null, totalBytes: 2048 }],
        }, { 'x-character-stats-epoch': 'epoch-same', 'x-character-stats-revision': '4' }))
        await flushUi()

        expect(activityCalls).toBe(1)
        expect(sizeCalls).toBe(1)
        expect(target.textContent).toContain('~2.0 KB')
    })

    test('refreshes stale activity@3 even when a concurrent size@5 response supersedes a delayed focus probe@4', async () => {
        const now = Date.now()
        const sixtyFiveDaysAgo = now - 65 * DAY_MS

        mockState.db = {
            characters: [
                {
                    chaId: 'char-superseded-probe',
                    name: 'Superseded Probe Target',
                    image: '',
                    chats: [{ id: 'chat-0', _stub: true }],
                    lastInteraction: sixtyFiveDaysAgo,
                    creation_date: sixtyFiveDaysAgo,
                },
            ],
            nodeOnlyArchivedCharacters: [],
            nodeOnlyHiddenCharacterIds: [],
            nodeOnlyPinnedCharacterIds: [],
            characterOrder: ['char-superseded-probe'],
            roundIcons: false,
        }

        const delayedProbe = makeDeferred<Response>()
        let activityCalls = 0
        let sizeCalls = 0
        let revisionCalls = 0
        mockState.authFetch.mockImplementation((url: string) => {
            if (url === '/api/db/stats/characters?view=activity') {
                activityCalls += 1
                if (activityCalls === 1) {
                    return Promise.resolve(makeJsonResponse({
                        view: 'activity',
                        epoch: 'epoch-sup',
                        revision: 3,
                        characters: [{ chaId: 'char-superseded-probe', archivedAt: null, recentActivity: sixtyFiveDaysAgo }],
                    }, { 'x-character-stats-epoch': 'epoch-sup', 'x-character-stats-revision': '3' }))
                }
                return Promise.resolve(makeJsonResponse({
                    view: 'activity',
                    epoch: 'epoch-sup',
                    revision: 5,
                    characters: [{ chaId: 'char-superseded-probe', archivedAt: null, recentActivity: now }],
                }, { 'x-character-stats-epoch': 'epoch-sup', 'x-character-stats-revision': '5' }))
            }
            if (url === '/api/db/stats/characters?view=size') {
                sizeCalls += 1
                return Promise.resolve(makeJsonResponse({
                    view: 'size',
                    estimated: true,
                    epoch: 'epoch-sup',
                    revision: 5,
                    characters: [{ chaId: 'char-superseded-probe', archivedAt: null, totalBytes: 4096 }],
                }, { 'x-character-stats-epoch': 'epoch-sup', 'x-character-stats-revision': '5' }))
            }
            if (url === '/api/db/stats/characters?view=revision') {
                revisionCalls += 1
                return delayedProbe.promise
            }
            throw new Error(`Unexpected authFetch URL: ${url}`)
        })

        const target = document.createElement('div')
        document.body.appendChild(target)
        component = mount(CharacterManager, { target, props: { inline: true } })
        await flushUi()

        selectUnusedFilter(target, '60')
        await flushUi()
        expect(activityCalls).toBe(1)
        expect(target.textContent).toContain('unusedSummary(1,0,0)')
        expect(visibleRowTexts(target).join(' ')).toContain('Superseded Probe Target')

        // Focus starts a probe that will eventually resolve with rev 4.
        window.dispatchEvent(new Event('focus'))
        await flushUi()
        expect(revisionCalls).toBe(1)

        // User switches sort to size; size returns rev 5 ahead of the delayed probe@4.
        const comboboxes = [...target.querySelectorAll<HTMLElement>('[role="combobox"]')]
        comboboxes[0].click()
        await flushUi()
        const sizeOption = [...document.querySelectorAll<HTMLElement>('[role="option"]')]
            .find((el) => (el.textContent ?? '').includes('sortByEstimatedSize'))
        sizeOption!.click()
        await flushUi()

        // Delayed probe@4 finally arrives after known rev is already 5 -> must not roll back or leave activity stale.
        delayedProbe.resolve(makeJsonResponse({
            view: 'revision',
            epoch: 'epoch-sup',
            revision: 4,
        }, { 'x-character-stats-epoch': 'epoch-sup', 'x-character-stats-revision': '4' }))
        await flushUi()

        expect(sizeCalls).toBe(1)
        expect(activityCalls).toBe(2)
        expect(getKnownServerStatsRevision()).toBe(5)
        expect(target.textContent).toContain('unusedSummary(0,0,0)')
        expect(visibleRowTexts(target).join(' ')).not.toContain('Superseded Probe Target')
    })

    test.each(['activity-first', 'size-first'] as const)(
        'accepts concurrent activity@4 and size@4 with zero redundant refetches when baseline revision 3 is already known (%s)',
        async (order) => {
            const now = Date.now()
            const sixtyFiveDaysAgo = now - 65 * DAY_MS

            mockState.db = {
                characters: [
                    {
                        chaId: 'char-known-concurrent',
                        name: 'Known Baseline Concurrent',
                        image: '',
                        chats: [{ id: 'chat-0', _stub: true }],
                        lastInteraction: sixtyFiveDaysAgo,
                        creation_date: sixtyFiveDaysAgo,
                    },
                ],
                nodeOnlyArchivedCharacters: [],
                nodeOnlyHiddenCharacterIds: [],
                nodeOnlyPinnedCharacterIds: [],
                characterOrder: ['char-known-concurrent'],
                roundIcons: false,
            }

            // Pre-seed known server baseline (epoch-known, revision 3) from an earlier save.
            const seedStorage = createTestNodeStorage(async () =>
                makeJsonResponse({ success: true }, {
                    'x-character-stats-epoch': 'epoch-known',
                    'x-character-stats-revision': '3',
                }),
            )
            await seedStorage.saveChatContent('char-known-concurrent', 0, 'chat-0', {
                id: 'chat-0',
                message: [{ role: 'user', data: 'seed', time: sixtyFiveDaysAgo }],
            })
            expect(getKnownServerStatsEpoch()).toBe('epoch-known')
            expect(getKnownServerStatsRevision()).toBe(3)

            const actDeferred = makeDeferred<Response>()
            const sizeDeferred = makeDeferred<Response>()
            let activityCalls = 0
            let sizeCalls = 0
            mockState.authFetch.mockImplementation((url: string) => {
                if (url === '/api/db/stats/characters?view=activity') {
                    activityCalls += 1
                    return actDeferred.promise
                }
                if (url === '/api/db/stats/characters?view=size') {
                    sizeCalls += 1
                    return sizeDeferred.promise
                }
                throw new Error(`Unexpected authFetch URL: ${url}`)
            })

            const target = document.createElement('div')
            document.body.appendChild(target)
            component = mount(CharacterManager, { target, props: { inline: true } })
            await flushUi()

            const comboboxes = [...target.querySelectorAll<HTMLElement>('[role="combobox"]')]
            comboboxes[0].click()
            await flushUi()
            const sizeOption = [...document.querySelectorAll<HTMLElement>('[role="option"]')]
                .find((el) => (el.textContent ?? '').includes('sortByEstimatedSize'))
            sizeOption!.click()
            await flushUi()

            expect(activityCalls).toBe(1)
            expect(sizeCalls).toBe(1)

            const resolveActivity = () => actDeferred.resolve(makeJsonResponse({
                view: 'activity',
                epoch: 'epoch-known',
                revision: 4,
                characters: [{ chaId: 'char-known-concurrent', archivedAt: null, recentActivity: now }],
            }, { 'x-character-stats-epoch': 'epoch-known', 'x-character-stats-revision': '4' }))

            const resolveSize = () => sizeDeferred.resolve(makeJsonResponse({
                view: 'size',
                estimated: true,
                epoch: 'epoch-known',
                revision: 4,
                characters: [{ chaId: 'char-known-concurrent', archivedAt: null, totalBytes: 3072 }],
            }, { 'x-character-stats-epoch': 'epoch-known', 'x-character-stats-revision': '4' }))

            if (order === 'activity-first') {
                resolveActivity()
                await flushUi()
                resolveSize()
                await flushUi()
            } else {
                resolveSize()
                await flushUi()
                resolveActivity()
                await flushUi()
            }

            expect(activityCalls).toBe(1)
            expect(sizeCalls).toBe(1)
            expect(getKnownServerStatsRevision()).toBe(4)
            expect(target.textContent).toContain('~3.0 KB')
        },
    )
})
