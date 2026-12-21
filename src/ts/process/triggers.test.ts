// @vitest-environment node

import { beforeEach, describe, expect, test, vi } from 'vitest'
import { runRegex } from './regexWorker'

const boundedRegexMock = vi.fn()

vi.mock('./boundedRegex', () => ({
  boundedRegex: (...args: unknown[]) => boundedRegexMock(...args),
}))

vi.mock('../parser/parser.svelte', () => ({
  risuChatParser: (text: string) => text,
}))

vi.mock('../storage/database.svelte', () => ({
  getCurrentCharacter: vi.fn(() => undefined),
  getCurrentChat: vi.fn(() => undefined),
  getDatabase: vi.fn(() => ({ characters: [], templateDefaultVariables: '', personas: [], selectedPersona: 0 })),
  setCurrentCharacter: vi.fn(),
  setDatabase: vi.fn(),
}))

vi.mock('./modules', () => ({
  getModuleTriggers: vi.fn(() => []),
}))

vi.mock('../stores.svelte', () => ({
  ReloadChatPointer: { update: vi.fn() },
  ReloadGUIPointer: { set: vi.fn(), subscribe: (fn: (v: number) => void) => (fn(0), () => undefined) },
  selectedCharID: { subscribe: (fn: (v: number) => void) => (fn(0), () => undefined) },
  CurrentTriggerIdStore: { set: vi.fn(), subscribe: (fn: (v: string | null) => void) => (fn(null), () => undefined) },
}))

vi.mock('./command', () => ({ processMultiCommand: vi.fn() }))
vi.mock('../util', () => ({
  parseKeyValue: (template?: string) =>
    template ? template.split('\n').map((line) => [line.slice(0, line.indexOf('=')), line.slice(line.indexOf('=') + 1)]) : [],
  sleep: vi.fn(async () => undefined),
}))
vi.mock('../tokenizer', () => ({ tokenize: vi.fn(async () => 0) }))
vi.mock('../alert', () => ({
  alertError: vi.fn(),
  alertInput: vi.fn(async () => ''),
  alertNormal: vi.fn(),
  alertSelect: vi.fn(async () => ''),
}))
vi.mock('./memory/hypamemory', () => ({ HypaProcesser: vi.fn() }))
vi.mock('./request/request', () => ({ requestChatData: vi.fn() }))
vi.mock('./request/shared', () => ({ collectStreamingText: vi.fn() }))
vi.mock('./stableDiff', () => ({ generateAIImage: vi.fn() }))
vi.mock('./files/inlays', () => ({ writeInlayImage: vi.fn() }))
vi.mock('./scriptings', () => ({ runScripted: vi.fn() }))
vi.mock('./infunctions', () => ({ calcString: vi.fn(() => 0) }))

import { runTrigger } from './triggers'

beforeEach(() => {
  vi.stubGlobal('safeStructuredClone', <T>(v: T): T => structuredClone(v))
  boundedRegexMock.mockReset()
  boundedRegexMock.mockImplementation(async (operation: any, pattern: string, flags: string, input: string, replacement?: string, resultFormat?: string) =>
    runRegex({ operation, pattern, flags, input, replacement, resultFormat })
  )
})

function makeChar(triggerscript: any[], extra: Record<string, unknown> = {}) {
  return {
    chaId: 'char-1',
    type: 'character',
    defaultVariables: '',
    globalLore: [],
    triggerscript,
    chats: [{ id: 'chat-1', message: [{ role: 'user', data: 'hello world' }], scriptstate: {} }],
    chatPage: 0,
    ...extra,
  } as any
}

describe('triggers security hardening', () => {
  test('routes V2 regex operations through boundedRegex and fails closed on worker rejection', async () => {
    boundedRegexMock.mockRejectedValue(new Error('Regex processing failed or exceeded its deadline'))

    const char = makeChar([
      {
        comment: 'test',
        type: 'display',
        conditions: [],
        effect: [
          { type: 'v2RegexTest', value: 'aaaa', valueType: 'value', regex: '(a+)+$', regexType: 'value', flags: '', flagsType: 'value', outputVar: 'testRes', indent: 0 },
          { type: 'v2ExtractRegex', value: 'abc', valueType: 'value', regex: '(a+)+$', regexType: 'value', flags: '', flagsType: 'value', result: '$1', resultType: 'value', outputVar: 'extRes', indent: 0 },
          { type: 'v2SplitString', source: 'a,b', sourceType: 'value', delimiter: '/,+/', delimiterType: 'regex', outputVar: 'splitRes', indent: 0 },
        ],
      },
    ])
    const tempVars: Record<string, string> = {}
    await runTrigger(char, 'display', {
      chat: char.chats[0],
      displayMode: true,
      displayData: 'x',
      tempVars,
    })

    expect(boundedRegexMock).toHaveBeenCalledTimes(3)
    expect(tempVars.testRes).toBe('0')
    expect(tempVars.extRes).toBe('')
    expect(tempVars.splitRes).toBe('["a,b"]')
  })

  test('routes exists regex condition, v2QuickSearchChat, v2GetLorebookByName, and v2ReplaceString through boundedRegex', async () => {
    const char = makeChar(
      [
        {
          comment: 'regex-ops',
          type: 'input',
          conditions: [{ type: 'exists', value: 'world', type2: 'regex', depth: 1 }],
          effect: [
            { type: 'v2QuickSearchChat', value: 'hello', valueType: 'value', condition: 'regex', depth: '1', depthType: 'value', outputVar: 'qs', indent: 0 },
            { type: 'v2GetLorebookByName', name: '^entry', nameType: 'value', outputVar: 'lb', indent: 0 },
            {
              type: 'v2ReplaceString',
              source: 'foo=123',
              sourceType: 'value',
              regex: 'foo=(\\d+)',
              regexType: 'value',
              result: '$1',
              resultType: 'value',
              replacement: '999',
              replacementType: 'value',
              flags: 'g',
              flagsType: 'value',
              outputVar: 'rep',
              indent: 0,
            },
          ],
        },
      ],
      {
        globalLore: [{ comment: 'EntryOne', content: 'c1' }, { comment: 'Other', content: 'c2' }],
      }
    )

    const result = await runTrigger(char, 'input', { chat: char.chats[0] })
    expect(result?.chat.scriptstate).toEqual({
      $qs: '1',
      $lb: '[0]',
      $rep: 'foo=999',
    })
    expect(boundedRegexMock.mock.calls.map((c) => c[0])).toEqual(['test', 'test', 'test', 'test', 'replaceFormat'])
  })

  test('bounds runaway v2Loop, v2LoopNTimes, and unmatched v2EndIndent', async () => {
    const char = makeChar([
      {
        comment: 'unmatched-end',
        type: 'display',
        conditions: [],
        effect: [
          { type: 'v2SetVar', operator: '+=', var: 'unmatchedCount', value: '1', valueType: 'value', indent: 0 },
          { type: 'v2EndIndent', endOfLoop: true, indent: 1 },
        ],
      },
      {
        comment: 'huge-loop',
        type: 'display',
        conditions: [],
        effect: [
          { type: 'v2LoopNTimes', value: '1000000000', valueType: 'value', indent: 0 },
          { type: 'v2SetVar', operator: '+=', var: 'iters', value: '1', valueType: 'value', indent: 1 },
          { type: 'v2EndIndent', endOfLoop: true, indent: 1 },
        ],
      },
    ])
    const tempVars: Record<string, string> = {}
    await runTrigger(char, 'display', {
      chat: char.chats[0],
      displayMode: true,
      displayData: 'x',
      tempVars,
    })

    expect(tempVars.unmatchedCount).toBe('1')
    expect(Number(tempVars.iters)).toBeLessThanOrEqual(10_001)
  }, 15_000)

  test('blocks prototype keys in v2 dict operations', async () => {
    const char = makeChar([
      {
        comment: 'dict-proto',
        type: 'input',
        conditions: [],
        effect: [
          { type: 'v2MakeDictVar', var: 'd', indent: 0 },
          { type: 'v2SetDictVar', var: 'd', varType: 'var', key: '__proto__', keyType: 'value', value: 'bad', valueType: 'value', indent: 0 },
          { type: 'v2SetDictVar', var: 'd', varType: 'var', key: 'constructor', keyType: 'value', value: 'bad', valueType: 'value', indent: 0 },
          { type: 'v2SetDictVar', var: 'd', varType: 'var', key: 'safe', keyType: 'value', value: 'ok', valueType: 'value', indent: 0 },
          { type: 'v2GetDictVar', var: 'd', varType: 'var', key: 'toString', keyType: 'value', outputVar: 'protoRead', indent: 0 },
          { type: 'v2HasDictKey', var: 'd', varType: 'var', key: 'constructor', keyType: 'value', outputVar: 'hasCtor', indent: 0 },
          { type: 'v2GetDictVar', var: 'd', varType: 'var', key: 'safe', keyType: 'value', outputVar: 'safeRead', indent: 0 },
        ],
      },
    ])

    const result = await runTrigger(char, 'input', { chat: char.chats[0] })
    expect(result?.chat.scriptstate?.$protoRead).toBe('null')
    expect(result?.chat.scriptstate?.$hasCtor).toBe('0')
    expect(result?.chat.scriptstate?.$safeRead).toBe('ok')
    expect(JSON.parse(String(result?.chat.scriptstate?.$d))).toEqual({ safe: 'ok' })
  })

  test('runRegex enforces split and output size limits', () => {
    expect(runRegex({ operation: 'exec', pattern: 'a(\\d+)', flags: '', input: 'a42' })).toEqual(['a42', '42'])
    expect(runRegex({ operation: 'split', pattern: ',', flags: '', input: 'a,b,c' })).toEqual(['a', 'b', 'c'])
    expect(() =>
      runRegex({ operation: 'split', pattern: ',', flags: '', input: 'a,'.repeat(2500) })
    ).toThrow(/output limit/i)
    expect(() =>
      runRegex({ operation: 'exec', pattern: 'a'.repeat(5000), flags: '', input: 'a' })
    ).toThrow(/processing limit/i)
  })
})
