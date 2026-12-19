import { writable } from 'svelte/store'
import { beforeEach, describe, expect, test, vi } from 'vitest'

const state = vi.hoisted(() => ({
    messages: [] as { role: string; data: string }[],
    lorebook: [] as any[],
}))

vi.mock(
    import('../../../storage/database.svelte'),
    () =>
        ({
            appVer: '1.18.0',
            getCurrentCharacter: () => ({
                chaId: 'char-1',
                name: 'Alice',
                firstMessage: 'Hi!',
                alternateGreetings: [],
                globalLore: state.lorebook,
                chatPage: 0,
                chats: [{ id: 'chat-1', fmIndex: -1, message: state.messages, localLore: [], scriptstate: {} }],
            }),
            getCurrentChat: () => ({ id: 'chat-1', fmIndex: -1, message: state.messages, localLore: [], scriptstate: {} }),
            getDatabase: () => ({
                characters: [{
                    chaId: 'char-1',
                    name: 'Alice',
                    firstMessage: 'Hi!',
                    alternateGreetings: [],
                    globalLore: state.lorebook,
                    chatPage: 0,
                    chats: [{ id: 'chat-1', fmIndex: -1, message: state.messages, localLore: [], scriptstate: {} }],
                }],
                globalChatVariables: {},
                templateDefaultVariables: '',
            }),
        }) as unknown as typeof import('../../../storage/database.svelte'),
)

vi.mock(import('../../../globalApi.svelte'), () => ({
    aiWatermarkingLawApplies: () => false,
    getFileSrc: () => Promise.resolve(''),
    prefetchAssetManifests: () => Promise.resolve(),
    resolvePrioritizedAssetManifestNames: () => Promise.resolve({}),
}))

vi.mock(import('../../../process/modules'), () => ({
    getModules: () => [],
    getModuleLorebooks: () => [],
    getModuleAssets: () => [],
}))

vi.mock(import('../../../process/scripts'), () => ({
    processScriptFull: async (_char: any, data: string) => ({ data, emoChanged: false }),
}))

vi.mock(import('../../../process/files/inlays'), () => ({
    getInlayInfosBatch: async () => ({}),
}))

vi.mock('../../../model/modellist', () => ({
    getModelInfo: () => ({ id: '', name: '', flags: [] }),
}))

vi.mock(import('../../../stores.svelte'), () => ({
    DBState: {
        db: {
            characters: [{
                chaId: 'char-1',
                name: 'Alice',
                firstMessage: 'Hi!',
                alternateGreetings: [],
                chatPage: 0,
                chats: [{ id: 'chat-1', fmIndex: -1, message: [], localLore: [], scriptstate: {} }],
                defaultVariables: '',
            }],
            globalChatVariables: {},
            templateDefaultVariables: '',
        },
    },
    selIdState: { selId: 0 },
    selectedCharID: writable(0),
    CurrentTriggerIdStore: writable(null),
}) as unknown as typeof import('../../../stores.svelte'))

const { risuChatParser } = await import('../../parser.svelte')

beforeEach(() => {
    state.messages = []
    state.lorebook = []
})

describe('risuChatParser callStack tracking', () => {
    test('{{history}}, {{userhistory}}, and {{charhistory}} do not fail with call stack limit after 19 messages', () => {
        for (let i = 0; i < 25; i++) {
            state.messages.push({ role: i % 2 === 0 ? 'user' : 'char', data: `msg-${i}` })
        }

        const history = JSON.parse(risuChatParser('{{history}}')) as string[]
        expect(history).toHaveLength(26) // firstMessage + 25 messages
        const parsedMessages = history.map((entry) => JSON.parse(entry))
        expect(parsedMessages[25].data).toBe('msg-24')
        expect(parsedMessages.some((m) => m.data.includes('Call stack limit reached'))).toBe(false)

        // 25 user messages for {{userhistory}}
        state.messages = Array.from({ length: 25 }, (_, i) => ({ role: 'user', data: `u-${i}` }))
        const userHistory = (JSON.parse(risuChatParser('{{userhistory}}')) as string[]).map((e) => JSON.parse(e))
        expect(userHistory).toHaveLength(25)
        expect(userHistory[24].data).toBe('u-24')
    })

    test('sequential {{call::fn}} invocations exceed 20 calls without hitting recursion limit, while true infinite recursion still stops', () => {
        const calls = '{{call::ping}}'.repeat(25)
        const seqResult = risuChatParser(`{{#func ping}}x{{/func}}${calls}`)
        expect(seqResult).toBe('x'.repeat(25))

        const recResult = risuChatParser('{{#func inf}}{{call::inf}}{{/func}}{{call::inf}}')
        expect(recResult).toBe('ERROR: Call stack limit reached')
    })
})

describe('CBS built-in regressions', () => {
    test('{{element}} / {{ele}} traverses multi-level JSON objects, double-encoded JSON arrays, and falsy leaf values', () => {
        // Space between adjacent } } avoids prematurely closing the outer CBS tag
        expect(risuChatParser('{{element::{"user":{"name":"John"} }::user::name}}')).toBe('John')
        expect(risuChatParser('{{ele::{"a":{"b":{"c":0} } }::a::b::c}}')).toBe('0')
        expect(risuChatParser('{{ele::{"flag":false}::flag}}')).toBe('false')
        expect(risuChatParser('{{ele::{"empty":""}::empty}}')).toBe('')
        expect(risuChatParser('{{ele::{"nested":{"x":1} }::nested}}')).toBe('{"x":1}')

        // Double-encoded array like {{lorebook}} (array of JSON strings)
        state.lorebook = [{ comment: 'Dragon Lore', content: 'Fire' }]
        expect(risuChatParser('{{ele::{{lorebook}}::0::comment}}')).toBe('Dragon Lore')
    })

    test('{{cbr::N}} repeats escaped newline rather than the tag name and clamps DoS counts', () => {
        expect(risuChatParser('{{cbr}}')).toBe('\\n')
        expect(risuChatParser('{{cbr::3}}')).toBe('\\n\\n\\n')
        expect(risuChatParser('{{cbr::0}}')).toBe('\\n')
        expect(risuChatParser('{{cbr::-5}}')).toBe('\\n')
        expect(risuChatParser('{{cbr::NaN}}')).toBe('\\n')
        expect(risuChatParser('{{cbr::Infinity}}')).toBe('\\n')
        expect(risuChatParser('{{cbr::1000000000}}')).toBe('\\n'.repeat(1000))
        expect(risuChatParser('{{cbr::9999999999}}')).toBe('\\n'.repeat(1000))
    })

    test('{{date::FORMAT::TIMESTAMP}} formats millisecond timestamps accurately and does not corrupt April/August with AM/PM token', () => {
        // April 15, 2024 15:30:00 UTC (mid-month so local timezone still falls in April 2024)
        const tsApril = Date.UTC(2024, 3, 15, 15, 30, 0)
        expect(risuChatParser(`{{date::YYYY::${tsApril}}}`)).toBe('2024')
        expect(risuChatParser(`{{date::MMMM::${tsApril}}}`)).toBe('April')
        expect(risuChatParser(`{{date::MMM::${tsApril}}}`)).toBe('Apr')

        // August 15, 2024 15:30:00 UTC
        const tsAugust = Date.UTC(2024, 7, 15, 15, 30, 0)
        expect(risuChatParser(`{{date::MMMM::${tsAugust}}}`)).toBe('August')
        expect(risuChatParser(`{{date::MMM::${tsAugust}}}`)).toBe('Aug')

        // {{time::FORMAT::TIMESTAMP}} uses the same millisecond timestamp contract
        expect(risuChatParser(`{{time::YYYY::${tsApril}}}`)).toBe('2024')
    })

    test('{{range}} supports descending ranges, guards non-positive steps, caps items, and stops on float stagnation', () => {
        expect(risuChatParser('{{range::[5]}}')).toBe('["0","1","2","3","4"]')
        expect(risuChatParser('{{range::[2,8,2]}}')).toBe('["2","4","6"]')
        expect(risuChatParser('{{range::[5,0,-1]}}')).toBe('["5","4","3","2","1"]')
        expect(risuChatParser('{{range::[0,5,0]}}')).toBe('[]')
        expect(risuChatParser('{{range::[0,5,-1]}}')).toBe('[]')

        const hugeRange = JSON.parse(risuChatParser('{{range::[0,100000000,1]}}')) as string[]
        expect(hugeRange).toHaveLength(10000)
        expect(hugeRange[0]).toBe('0')
        expect(hugeRange[9999]).toBe('9999')

        const tinyStepRange = JSON.parse(risuChatParser('{{range::[0,10,1e-9]}}')) as string[]
        expect(tinyStepRange).toHaveLength(10000)

        expect(JSON.parse(risuChatParser('{{range::[10000000000000000,10000000000000010,1]}}'))).toEqual([
            '10000000000000000',
        ])
        expect(JSON.parse(risuChatParser('{{range::[10000000000000010,10000000000000000,-1]}}'))).toEqual([
            '10000000000000010',
            '10000000000000008',
        ])
    })

    test('{{arrayassert}}, {{dice}}, {{roll}}, and {{rollp}} bound allocation and loop counts against DoS', () => {
        expect(risuChatParser('{{arrayassert::["a"]::5::b}}')).toBe('["a",null,null,null,null,"b"]')
        expect(risuChatParser('{{arrayassert::["a"]::100000000::b}}')).toBe('["a"]')
        expect(risuChatParser('{{arrayassert::["a"]::10000::b}}')).toBe('["a"]')
        expect(risuChatParser('{{arrayassert::["a"]::Infinity::b}}')).toBe('["a"]')

        expect(risuChatParser('{{dice::2d1}}')).toBe('2')
        expect(risuChatParser('{{roll::3d1}}')).toBe('3')
        expect(risuChatParser('{{rollp::3d1}}')).toBe('3')

        expect(risuChatParser('{{dice::1000000000d1}}')).toBe('1000')
        expect(risuChatParser('{{roll::1000000000d1}}')).toBe('1000')
        expect(risuChatParser('{{rollp::1000000000d1}}')).toBe('1000')

        expect(risuChatParser('{{dice::Infinityd6}}')).toBe('NaN')
        expect(risuChatParser('{{roll::Infinityd6}}')).toBe('NaN')
        expect(risuChatParser('{{rollp::Infinityd6}}')).toBe('NaN')
    })

    test('{{lastmessage}} returns empty string instead of throwing/leaking on empty chat', () => {
        state.messages = []
        expect(risuChatParser('{{lastmessage}}')).toBe('')
    })
})
