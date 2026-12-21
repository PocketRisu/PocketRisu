import { writable } from 'svelte/store'
import { beforeEach, describe, expect, test, vi } from 'vitest'
import { runRegex } from './regexWorker'

vi.mock('./boundedRegex', () => ({
    boundedRegex: async (
        operation: 'test' | 'match' | 'matchAll' | 'replace' | 'exec' | 'split' | 'replaceFormat',
        pattern: string,
        flags: string,
        input: string,
        replacement?: string,
        resultFormat?: string,
    ) => runRegex({ operation, pattern, flags, input, replacement, resultFormat }),
}))

vi.mock('../parser/chatML', () => ({ parseChatML: () => null }))
vi.mock('../parser/parser.svelte', () => ({
    risuChatParser: (text: string) => text,
}))
let dbRef: any
vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => dbRef,
    getCurrentCharacter: () => null,
    getCurrentChat: () => null,
    setCurrentCharacter: () => {},
    setDatabase: () => {},
}))
vi.mock('./sendContext', () => ({
    resolveSendTarget: () => null,
    withSendContext: (_ctx: any, fn: () => any) => fn(),
}))
vi.mock('../tokenizer', () => ({ tokenize: async () => 0 }))
vi.mock('./modules', () => ({ getModuleTriggers: () => [] }))
vi.mock('../stores.svelte', () => ({
    ReloadChatPointer: writable({}),
    ReloadGUIPointer: writable(0),
    selectedCharID: writable(0),
    CurrentTriggerIdStore: writable(null),
}))
vi.mock('./command', () => ({ processMultiCommand: async () => {} }))
vi.mock('../util', () => ({ parseKeyValue: () => [], sleep: async () => {} }))
vi.mock('../alert', () => ({
    alertError: () => {},
    alertInput: async () => '',
    alertNormal: () => {},
    alertSelect: async () => '',
}))
vi.mock('./request/request', () => ({ requestChatData: async () => ({ type: 'fail', result: '' }) }))
vi.mock('./request/shared', () => ({ collectStreamingText: async () => '' }))
vi.mock('./stableDiff', () => ({ generateAIImage: async () => null }))
vi.mock('./files/inlays', () => ({ writeInlayImage: async () => 'inlay' }))
vi.mock('./scriptings', () => ({
    runLuaEditTrigger: async (_char: any, _mode: any, data: string) => data,
    runScripted: async (_code: any, arg: any) => ({ chat: arg.chat, stopSending: false }),
}))
vi.mock('./infunctions', () => ({ calcString: () => 0 }))
vi.mock('./memory/hypamemory', () => ({ HypaProcesser: class {} }))

const { runTrigger } = await import('./triggers')

function makeChat() {
    return { id: 'ch1', message: [{ role: 'user', data: 'hello 5' }], fmIndex: -1 } as any
}

function makeChar(effects: any[], overrides: any = {}) {
    return {
        type: 'character',
        chaId: 'c1',
        lowLevelAccess: true,
        triggerscript: [{ comment: 't', type: 'output', conditions: [], effect: effects }],
        globalLore: [{
            key: 'hello',
            comment: 'greet',
            content: 'GREET',
            mode: 'normal',
            insertorder: 100,
            alwaysActive: false,
            secondkey: '',
            selective: false,
        }],
        defaultVariables: '',
        chats: [makeChat()],
        chatPage: 0,
        emotionImages: [],
        ...overrides,
    } as any
}

beforeEach(() => {
    dbRef = { characters: [], presetRegex: [], templateDefaultVariables: '' }
})

describe('v2 lorebook effects against object loreBook entries', () => {
    test('get/modify/activation use named fields, not array indexes', async () => {
        const char = makeChar([
            { type: 'v2GetLorebook', target: 'greet', targetType: 'value', outputVar: 'l1', indent: 0 },
            { type: 'v2GetLorebookEntry', index: '0', indexType: 'value', outputVar: 'l2', indent: 0 },
            { type: 'v2GetLorebookIndexViaName', name: 'greet', nameType: 'value', outputVar: 'l3', indent: 0 },
            { type: 'v2GetLorebookCount', outputVar: 'l4', indent: 0 },
            { type: 'v2ModifyLorebook', target: 'greet', targetType: 'value', value: 'NEW', valueType: 'value', indent: 0 },
            { type: 'v2SetLorebookActivation', index: '0', indexType: 'value', value: true, indent: 0 },
        ])
        dbRef.characters = [char]

        const result = await runTrigger(char, 'output', { chat: makeChat() })
        const state = (result as any).chat.scriptstate

        expect(state['$l1']).toBe('GREET')
        expect(state['$l2']).toBe('GREET')
        expect(state['$l3']).toBe('0')
        expect(state['$l4']).toBe('1')
        // The write-back target is the live character in the database.
        expect(dbRef.characters[0].globalLore[0].content).toBe('NEW')
        expect(dbRef.characters[0].globalLore[0].alwaysActive).toBe(true)
        // No dead numeric properties may appear on the entry.
        expect(Object.keys(dbRef.characters[0].globalLore[0])).not.toContain('1')
        expect(Object.keys(dbRef.characters[0].globalLore[0])).not.toContain('2')
    })

    test('activation with an out-of-range or unset index does not crash', async () => {
        const char = makeChar([
            { type: 'v2SetLorebookActivation', index: '9', indexType: 'value', value: true, indent: 0 },
            { type: 'v2SetLorebookActivation', index: 'missing', indexType: 'var', value: true, indent: 0 },
        ])
        dbRef.characters = [char]

        const result = await runTrigger(char, 'output', { chat: makeChat() })
        expect(result).not.toBeNull()
        expect(dbRef.characters[0].globalLore[0].alwaysActive).toBe(false)
    })
})

describe('v1 extractRegex with a non-matching regex', () => {
    test('sets the stripped result instead of throwing on null', async () => {
        const char = makeChar([
            { type: 'extractRegex', value: 'abc', regex: '(\\d+)', flags: '', result: '$1|$&|$$', inputVar: 'out' },
            { type: 'extractRegex', value: 'abc 123', regex: '(\\d+)', flags: '', result: '$1|$&|$$', inputVar: 'out2' },
        ])
        dbRef.characters = [char]

        const result = await runTrigger(char, 'output', { chat: makeChat() })
        const state = (result as any).chat.scriptstate

        expect(state['$out']).toBe('||$')
        expect(state['$out2']).toBe('123|123|$')
    })
})

describe('regex conditions and quick search', () => {
    test('exists condition with an invalid regex fails the trigger instead of throwing', async () => {
        const char = makeChar(
            [{ type: 'v2SetVar', operator: '=', valueType: 'value', var: 'ran', value: '1', indent: 0 }],
            {}
        )
        char.triggerscript[0].conditions = [{ type: 'exists', value: '[', type2: 'regex', depth: 5 }]
        dbRef.characters = [char]

        const result = await runTrigger(char, 'output', { chat: makeChat() })
        const state = (result as any)?.chat?.scriptstate
        expect(state?.['$ran']).toBeUndefined()

        // A valid regex still passes.
        const char2 = makeChar(
            [{ type: 'v2SetVar', operator: '=', valueType: 'value', var: 'ran', value: '1', indent: 0 }]
        )
        char2.triggerscript[0].conditions = [{ type: 'exists', value: '\\d+', type2: 'regex', depth: 5 }]
        dbRef.characters = [char2]
        const result2 = await runTrigger(char2, 'output', { chat: makeChat() })
        expect((result2 as any).chat.scriptstate['$ran']).toBe('1')
    })

    test('v2QuickSearchChat with an invalid regex outputs 0 instead of throwing', async () => {
        const char = makeChar([
            { type: 'v2QuickSearchChat', value: '[', valueType: 'value', condition: 'regex', depth: '5', depthType: 'value', outputVar: 'qs', indent: 0 },
            { type: 'v2QuickSearchChat', value: '\\d+', valueType: 'value', condition: 'regex', depth: '5', depthType: 'value', outputVar: 'qs2', indent: 0 },
        ])
        dbRef.characters = [char]

        const result = await runTrigger(char, 'output', { chat: makeChat() })
        const state = (result as any).chat.scriptstate
        expect(state['$qs']).toBe('0')
        expect(state['$qs2']).toBe('1')
    })
})