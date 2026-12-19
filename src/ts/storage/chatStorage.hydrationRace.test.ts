import { beforeEach, describe, expect, test, vi } from 'vitest'

const { fetchChatMock } = vi.hoisted(() => ({
    fetchChatMock: vi.fn(),
}))

vi.mock('../globalApi.svelte', () => ({
    forageStorage: { realStorage: { fetchChatContent: vi.fn() } },
}))

vi.mock('./database.svelte', () => ({
    isChatStub: (c: any) => c?._stub === true,
}))

vi.mock('./chatDeltaSync', () => ({
    createChatDeltaSync: () => ({
        fetchChat: fetchChatMock,
        saveChat: vi.fn(),
    }),
    indexedDbChatCopies: {
        get: vi.fn(),
        set: vi.fn(),
        delete: vi.fn(),
    },
}))

const { ensureChatHydrated } = await import('./chatStorage')

describe('ensureChatHydrated index re-lookup across yield', () => {
    beforeEach(() => {
        fetchChatMock.mockReset()
    })

    test('applies hydrated chat at shifted index when sibling chat is deleted while yielding', async () => {
        const chatA: any = { id: 'chat-a', name: 'A', message: [], note: '', localLore: [], fmIndex: -1, _placeholder: true }
        const chatB: any = { id: 'chat-b', name: 'B', message: [], note: '', localLore: [], fmIndex: -1, _placeholder: true }
        const chats = [chatA, chatB]

        let triggerRaf: ((ts: number) => void) | null = null
        const origRaf = globalThis.requestAnimationFrame
        const origHiddenDesc = Object.getOwnPropertyDescriptor(document, 'hidden')
        Object.defineProperty(document, 'hidden', { configurable: true, get: () => false })
        globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
            triggerRaf = cb
            return 1
        }) as any

        fetchChatMock.mockResolvedValue({
            id: 'chat-b',
            name: 'B hydrated',
            message: [{ role: 'char', data: 'hello' }],
            note: '',
            localLore: [],
            fmIndex: -1,
        })

        try {
            const p = ensureChatHydrated(chats as any, 1, 'char-1')
            // Wait until requestAnimationFrame has been registered after fetchChat resolves
            await vi.waitFor(() => expect(triggerRaf).not.toBeNull())
            // Delete earlier sibling while yielding before applying full chat
            chats.splice(0, 1)
            triggerRaf!(0)

            const res = await p
            expect(res?.name).toBe('B hydrated')
            expect(chats).toHaveLength(1)
            expect(chats[0].id).toBe('chat-b')
            expect((chats[0] as any)._placeholder).toBeUndefined()
        } finally {
            globalThis.requestAnimationFrame = origRaf
            if (origHiddenDesc) {
                Object.defineProperty(document, 'hidden', origHiddenDesc)
            } else {
                delete (document as any).hidden
            }
        }
    })

    test('skips applying if the target chat itself is removed while yielding', async () => {
        const chatA: any = { id: 'chat-a', name: 'A', message: [], note: '', localLore: [], fmIndex: -1, _placeholder: true }
        const chats = [chatA]

        let triggerRaf: ((ts: number) => void) | null = null
        const origRaf = globalThis.requestAnimationFrame
        const origHiddenDesc = Object.getOwnPropertyDescriptor(document, 'hidden')
        Object.defineProperty(document, 'hidden', { configurable: true, get: () => false })
        globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
            triggerRaf = cb
            return 1
        }) as any

        fetchChatMock.mockResolvedValue({
            id: 'chat-a',
            name: 'A hydrated',
            message: [{ role: 'char', data: 'hello' }],
            note: '',
            localLore: [],
            fmIndex: -1,
        })

        try {
            const p = ensureChatHydrated(chats as any, 0, 'char-1')
            await vi.waitFor(() => expect(triggerRaf).not.toBeNull())
            chats.splice(0, 1)
            triggerRaf!(0)

            const res = await p
            expect(res).toBeNull()
            expect(chats).toHaveLength(0)
        } finally {
            globalThis.requestAnimationFrame = origRaf
            if (origHiddenDesc) {
                Object.defineProperty(document, 'hidden', origHiddenDesc)
            } else {
                delete (document as any).hidden
            }
        }
    })
})
