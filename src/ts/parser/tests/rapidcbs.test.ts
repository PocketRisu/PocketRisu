import { readFileSync } from 'node:fs'
import { initPanpkaRcbs, rcbsChatParser } from '@panpka/rapidcbs'
import { writable } from 'svelte/store'
import { beforeEach, describe, expect, test, vi } from 'vitest'
import type { Database } from '../../storage/database.svelte'
import { DBState } from '../../stores.svelte'
import { risuChatParser } from '../parser.svelte'
import { loadRapidCBS } from '../rapidcbs'

//#region module mocks

const state = vi.hoisted(() => ({ db: {} as Database }))

vi.mock('@panpka/rapidcbs', { spy: true })
vi.mock('@panpka/rapidcbs/rcbs.wasm?url', () => ({
  default: readFileSync('node_modules/@panpka/rapidcbs/dist/rcbs.wasm'),
}))

vi.mock(
  import('../../storage/database.svelte'),
  () =>
    ({
      appVer: '1234.5.67',
      getCurrentCharacter: () => state.db.characters[0],
      getCurrentChat: () => state.db.characters[0].chats[0],
      getDatabase: () => state.db,
    }) as typeof import('../../storage/database.svelte'),
)

vi.mock(import('../../globalApi.svelte'), () => ({
  aiWatermarkingLawApplies: () => false,
  getFileSrc: () => Promise.resolve(''),
}))

vi.mock(
  import('../../stores.svelte'),
  () =>
    ({
      DBState: state,
      selIdState: { selId: 0 },
      selectedCharID: writable(0),
      CurrentTriggerIdStore: writable(null),
      moduleUpdate: writable(0),
    }) as unknown as typeof import('../../stores.svelte'),
)

//#endregion

const createDb = () => ({
  characters: [
    {
      type: 'character',
      name: 'Bot',
      chaId: 'c',
      personality: 'kind {{user}}',
      desc: 'desc {{char}}',
      exampleMessage: 'example',
      firstMessage: 'hi {{user}}',
      alternateGreetings: [],
      emotionImages: [['happy', 'path']],
      additionalAssets: [['smile', 'path', 'png'], ['hidden', 'path2', 'png']],
      prebuiltAssetCommand: true,
      prebuiltAssetExclude: ['path2'],
      globalLore: [{ key: 'char' }],
      defaultVariables: 'fallback=5',
      chatPage: 0,
      chats: [
        {
          id: 'chat',
          fmIndex: -1,
          note: '',
          localLore: [{ key: 'chat' }],
          scriptstate: { $hp: '7' },
          message: [
            { role: 'user', data: 'one {{char}}', time: 1_760_000_000_000 },
            { role: 'char', data: 'two {{getvar::hp}}' },
          ],
        },
      ],
    },
  ],
  username: 'User',
  personaPrompt: 'persona {{char}}',
  personas: [],
  mainPrompt: 'main {{char}}',
  jailbreak: 'jailbreak',
  globalNote: 'note',
  promptTemplate: [{ type: 'authornote', defaultText: 'author {{user}}' }],
  globalChatVariables: { toggle_on: '1' },
  templateDefaultVariables: '',
  modules: [{ id: 'm', name: 'Module', namespace: 'ns', assets: [['icon', 'path', 'png']], lorebook: [{ key: 'mod' }] }],
  enabledModules: ['m'],
  aiModel: 'claude-opus-4-6',
  subModel: 'claude-haiku-4-5-20251001',
  maxContext: 4000,
  language: 'en',
})

const render = (text: string, useRapidCBS: boolean, arg: Parameters<typeof risuChatParser>[1] = {}) => {
  DBState.db = { ...createDb(), useRapidCBS } as unknown as Database
  const output = risuChatParser(text, { chatID: 1, runVar: true, ...arg })
  return { output, variables: DBState.db.characters[0].chats[0].scriptstate }
}

const expectSame = (text: string, arg?: Parameters<typeof risuChatParser>[1]) => {
  const builtIn = render(text, false, arg)
  expect(rcbsChatParser).not.toHaveBeenCalled()
  expect(render(text, true, arg)).toEqual(builtIn)
  expect(rcbsChatParser).toHaveBeenCalledOnce()
  expect(rcbsChatParser).toHaveReturned()
  return builtIn
}

beforeEach(() => {
  vi.mocked(rcbsChatParser).mockClear()
})

// Runs first: the engine stays loaded after the first success.
test('keeps using the legacy parser when the engine fails to load', async () => {
  const error = vi.spyOn(console, 'error').mockImplementation(() => {})
  vi.mocked(initPanpkaRcbs).mockRejectedValueOnce(new Error('no wasm'))
  await loadRapidCBS()

  expect(render('{{setvar::hp::1}}{{user}}', true)).toEqual({ output: 'User', variables: { $hp: '1' } })
  expect(rcbsChatParser).not.toHaveBeenCalled()
  expect(error).toHaveBeenCalledOnce()
  error.mockRestore()
})

describe('with the engine loaded', () => {
  beforeEach(loadRapidCBS)

  test('is off by default', () => {
    DBState.db = createDb() as unknown as Database
    expect(risuChatParser('{{user}}')).toBe('User')
    expect(rcbsChatParser).not.toHaveBeenCalled()
  })

  test('stores the same variable as the legacy parser from both #when branches', () => {
    const text = '{{#when::1}}{{setvar::v::yes}}{{:else}}{{setvar::v::no}}{{/when}}{{getvar::v}}'
    expect(expectSame(text).variables).toEqual({ $hp: '7', $v: 'no' })
  })

  test.each([
    '{{char}} {{user}} <user> {{persona}} {{personality}} {{description}} {{scenario}} {{exampledialogue}}',
    '{{mainprompt}} {{jb}} {{globalnote}} {{authornote}} {{trigger_id}} {{role}}',
    '{{history}} {{userhistory}} {{charhistory}} {{previoususerchat}} {{previouscharchat}} {{lastmessage}} {{lastmessageid}}',
    '{{chatindex}} {{firstmsgindex}} {{messagetime}} {{messageunixtimearray}} {{isfirstmsg}}',
    '{{lorebook}} {{assetlist}} {{chardisplayasset}} {{emotionlist}}',
    '{{moduleenabled::ns}} {{moduleenabled::x}} {{moduleassetlist::ns}} {{moduleassetlist::x}}',
    '{{metadata::version}} {{metadata::mobile}} {{metadata::risutype}} {{metadata::modelname}} {{model}} {{axmodel}} {{prefillsupported}} {{maxcontext}}',
    '{{getvar::hp}} {{getvar::fallback}} {{getvar::missing}} {{getglobalvar::toggle_on}} {{getglobalvar::missing}}',
    '{{setvar::hp::1}}{{addvar::hp::2}}{{setdefaultvar::mp::3}}{{getvar::hp}} {{? $hp + $mp * 2}}',
    '{{setvar::fallback}}{{getvar::fallback}} {{setvar::hp}}{{getvar::hp}}',
    '{{#each [1,2,3] as n}}{{addvar::hp::{{slot::n}}}}{{getvar::hp}},{{/each}}{{#if 0}}{{setvar::skipped::1}}{{/if}}',
    '{{#func f a}}{{setvar::hp::{{arg::0}}}}{{/func}}{{call::f::9}}{{getvar::hp}}',
    '{{risu}} {{risu::60}}{{setvar::logo::{{risu}}}}{{getvar::logo}}',
  ])('matches the legacy parser: %s', (text) => {
    expectSame(text)
  })

  test.each([{ runVar: false }, { rmVar: true }, { visualize: true }, { tokenizeAccurate: true }, { consistantChar: true }, { chatID: -1 }])(
    'matches the legacy parser with %o',
    (arg) => {
      expectSame('{{char}} {{user}} {{messagetime}} {{chatindex}} {{setvar::hp::1}}{{getvar::hp}} {{comment::a}}', arg)
    },
  )

  test('does not write variables twice when a render fails halfway', async () => {
    const error = vi.spyOn(console, 'error').mockImplementation(() => {})
    const { rcbsChatParser: original } = await vi.importActual<typeof import('@panpka/rapidcbs')>('@panpka/rapidcbs')
    vi.mocked(rcbsChatParser).mockImplementationOnce((text, args) => {
      original(text, args)
      throw new Error('failed after the writes')
    })

    expect(render('{{addvar::hp::1}}{{getvar::hp}}', true)).toEqual({ output: '8', variables: { $hp: '8' } })
    expect(rcbsChatParser).toHaveBeenCalledOnce()
    expect(error).toHaveBeenCalledOnce()
    error.mockRestore()
  })

  test('leaves calls with parser state to the legacy parser', () => {
    render('{{user}}', true, { var: {} })
    render('{{user}}', true, { functions: new Map() })
    render('{{user}}', true, { callStack: 1 })
    expect(rcbsChatParser).not.toHaveBeenCalled()
  })
})
