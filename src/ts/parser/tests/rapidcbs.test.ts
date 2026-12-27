import { readFileSync } from 'node:fs'
import { initPanpkaRcbs, rcbsChatParser } from '@panpka/rapidcbs'
import { writable } from 'svelte/store'
import { beforeEach, describe, expect, test, vi } from 'vitest'
import type { Database } from '../../storage/database.svelte'
import { cacheFullAssetManifest } from '../../storage/assetManifestCache'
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

const render = (text: string, useLegacyCBS: boolean, arg: Parameters<typeof risuChatParser>[1] = {}) => {
  DBState.db = { ...createDb(), useLegacyCBS } as unknown as Database
  const output = risuChatParser(text, { chatID: 1, runVar: true, ...arg })
  return { output, variables: DBState.db.characters[0].chats[0].scriptstate }
}

const expectSame = (text: string, arg?: Parameters<typeof risuChatParser>[1]) => {
  const builtIn = render(text, true, arg)
  expect(rcbsChatParser).not.toHaveBeenCalled()
  expect(render(text, false, arg)).toEqual(builtIn)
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

  expect(render('{{setvar::hp::1}}{{user}}', false)).toEqual({ output: 'User', variables: { $hp: '1' } })
  expect(rcbsChatParser).not.toHaveBeenCalled()
  expect(error).toHaveBeenCalledOnce()
  error.mockRestore()
})

describe('with the engine loaded', () => {
  beforeEach(loadRapidCBS)

  test('defaults to upstream lazy #when and switches immediately to legacy evaluation', () => {
    DBState.db = createDb() as unknown as Database
    const text = '{{#when::1}}{{setvar::v::yes}}{{:else}}{{setvar::v::no}}{{/when}}{{getvar::v}}'
    const chat = DBState.db.characters[0].chats[0]
    expect(risuChatParser(text, { runVar: true })).toBe('yes')
    expect(chat.scriptstate.$v).toBe('yes')
    DBState.db.useLegacyCBS = true
    expect(risuChatParser(text, { runVar: true })).toBe('no')
    expect(chat.scriptstate.$v).toBe('no')
    DBState.db.useLegacyCBS = false
    expect(risuChatParser(text, { runVar: true })).toBe('yes')
    expect(rcbsChatParser).toHaveBeenCalledTimes(2)
  })

  test('keeps upstream #pure and timestamp semantics', () => {
    expect(render('{{#func f}}hi{{/func}}{{#pure}}{{call::f}}{{/pure}}', false).output).toBe('{{call::f}}')
    expect(render('{{date::YYYY::1700000000000}}', false).output).toBe('2023')
  })

  test('runs CBS without a selected character and discards writes without a chat', () => {
    DBState.db = createDb() as unknown as Database
    DBState.db.characters = []
    expect(risuChatParser('{{setvar::v::1}}{{char}} {{#if 1}}ok{{/}}', { chara: 'Preview', runVar: true })).toBe('Preview ok')
    expect(rcbsChatParser).toHaveReturned()
  })

  test('uses the upstream bot placeholder only when counting tokens without a character', () => {
    DBState.db = createDb() as unknown as Database
    DBState.db.characters = []
    const template = '{{char}}|{{main_prompt}}|{{description}}'
    expect(risuChatParser(template, { tokenizeAccurate: true })).toBe('bot|main bot|{{description}}')
    expect(risuChatParser('{{char}}', { tokenizeAccurate: true, consistantChar: true })).toBe('botname')
    expect(risuChatParser('{{char}}', { tokenizeAccurate: true, chara: 'Preview' })).toBe('Preview')
    expect(risuChatParser('{{char}}')).toBe('{{char}}')
    expect(rcbsChatParser).toHaveReturnedTimes(4)
  })

  test('reads prompts, model and language from the supplied database for this render only', () => {
    DBState.db = createDb() as unknown as Database
    const db = {
      ...createDb(),
      mainPrompt: 'custom {{char}}',
      jailbreak: 'custom JB',
      jailbreakToggle: true,
      globalNote: 'custom note',
      promptTemplate: [{ type: 'authornote', defaultText: 'custom AN' }],
      aiModel: 'gpt-4o',
      subModel: 'gpt-4o-mini',
      maxContext: 8192,
      language: 'ko',
    } as unknown as Database
    db.characters[0].name = 'Other'
    const template = '{{main_prompt}}|{{jb}}|{{jbtoggled}}|{{global_note}}|{{author_note}}|{{model}}|{{axmodel}}|{{maxcontext}}|{{metadata::language}}'
    expect(risuChatParser(template, { db })).toBe('custom Other|custom JB|1|custom note|custom AN|gpt-4o|gpt-4o-mini|8192|ko')
    expect(risuChatParser('{{main_prompt}}|{{maxcontext}}')).toBe('main Bot|4000')
    expect(rcbsChatParser).toHaveReturnedTimes(2)
  })

  test('uses the supplied character and chat for history, assets and token counting', () => {
    DBState.db = createDb() as unknown as Database
    const db = createDb() as unknown as Database
    const char = db.characters[0]
    char.name = 'Other'
    char.firstMessage = 'hello {{char}}'
    char.additionalAssets = [['other', 'other.png', 'png']]
    const chat = char.chats[0]
    chat.note = 'note for {{char}}'
    chat.message = [{ role: 'user', data: 'hello there', time: 1700000000000 }]
    expect(risuChatParser('{{description}}|{{author_note}}|{{assetlist}}|{{previoususerchat}}|{{messageunixtimearray}}', { db, chatID: 1 }))
      .toBe('desc Other|note for Other|["other"]|hello there|["1700000000000"]')
    const history = JSON.parse(risuChatParser('{{history}}', { db }))
    expect(history.map((item: string) => JSON.parse(item).data)).toEqual(['hello Other', 'hello there'])
    db.characters = []
    expect(risuChatParser('{{char}}', { db, tokenizeAccurate: true })).toBe('bot')
    expect(rcbsChatParser).toHaveReturnedTimes(3)
  })

  test('keeps chat variable writes on the active chat as upstream does with a supplied database', () => {
    DBState.db = createDb() as unknown as Database
    const db = createDb() as unknown as Database
    db.characters[0].chats[0].scriptstate.$hp = '40'
    expect(risuChatParser('{{addvar::hp::1}}{{getvar::hp}}', { db, runVar: true })).toBe('8')
    expect(DBState.db.characters[0].chats[0].scriptstate.$hp).toBe('8')
    expect(db.characters[0].chats[0].scriptstate.$hp).toBe('40')
    expect(rcbsChatParser).toHaveReturned()
  })

  test('reads cached character and module manifests and respects display exclusions', () => {
    DBState.db = createDb() as unknown as Database
    const char = DBState.db.characters[0]
    const mod = DBState.db.modules[0]
    const manifest = { id: 'rapidcbs-char', count: 2, version: 1, sha256: 'test' }
    char.additionalAssets = undefined
    char.additionalAssetManifest = manifest
    mod.id = 'manifest-module'
    DBState.db.enabledModules = [mod.id]
    mod.assets = undefined
    mod.assetManifest = { ...manifest, id: 'rapidcbs-mod', count: 1 }
    cacheFullAssetManifest(manifest.id, [['shown', 'path', 'png'], ['hidden', 'path2', 'png']])
    cacheFullAssetManifest(mod.assetManifest.id, [['icon', 'path3', 'png']])
    expect(risuChatParser('{{assetlist}}|{{chardisplayasset}}|{{moduleassetlist::ns}}')).toBe(
      '["shown","hidden"]|["shown"]|["icon"]',
    )
    expect(rcbsChatParser).toHaveReturned()
  })

  test('keeps history usable after the selected alternate greeting is deleted', () => {
    DBState.db = createDb() as unknown as Database
    const chat = DBState.db.characters[0].chats[0]
    chat.fmIndex = 0
    const history = JSON.parse(risuChatParser('{{history}}')).map((item: string) => JSON.parse(item).data)
    expect(history).toEqual(['', 'one Bot', 'two 7'])
    expect(rcbsChatParser).toHaveReturned()
  })

  test('preserves literal HTML and uses the upstream logo path inside nested expressions', () => {
    const html = '<img src="/logo2.png">'
    const result = render('{{setvar::v::' + html + '}}{{getvar::v}}', false)
    expect(result.output).toBe(html)
    expect(result.variables.$v).toBe(html)
    const logo = render('{{risu}}', false).output
    expect(logo).toContain('/logo2.png')
    expect(render('{{length::{{risu}}}}', false).output).toBe(String(logo.length))
  })

  test.each([
    ['depth budget', 'ERROR: Call stack limit reached'],
    ['alloc budget', 'ERROR: Allocation limit reached'],
  ])('stops at the upstream %s limit without replaying writes', (reason, message) => {
    const error = vi.spyOn(console, 'error').mockImplementation(() => {})
    vi.mocked(rcbsChatParser).mockImplementationOnce(() => { throw new Error('RCBS: ' + reason + ' exceeded') })
    expect(render('{{addvar::hp::1}}', false)).toEqual({ output: message, variables: { $hp: '7' } })
    error.mockRestore()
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

    expect(render('{{addvar::hp::1}}{{getvar::hp}}', false)).toEqual({ output: '8', variables: { $hp: '8' } })
    expect(rcbsChatParser).toHaveBeenCalledOnce()
    expect(error).toHaveBeenCalledOnce()
    error.mockRestore()
  })

  test('leaves calls with parser state to the legacy parser', () => {
    render('{{user}}', false, { var: {} })
    render('{{user}}', false, { functions: new Map() })
    render('{{user}}', false, { callStack: 1 })
    expect(rcbsChatParser).not.toHaveBeenCalled()
  })
})
