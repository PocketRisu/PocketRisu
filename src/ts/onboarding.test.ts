import { readFileSync } from 'node:fs'
import { writable } from 'svelte/store'
import { beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'
import {
  applyOnboardingAnswers,
  createOnboarding,
  createOnboardingQuestion,
  getActiveOnboarding,
  getOptionValue,
  isOnboardingPending,
  isQuestionAnswered,
  parseMultipleValue,
  readFormAnswers,
  normalizeOnboarding,
  onboardingActionAttr,
  onboardingVarModeAttr,
  onboardingVarNameAttr,
  onboardingVarValueAttr,
  toggleMultipleValue,
} from './onboarding'
import { setChatVar } from './parser/chatVar.svelte'
import { parseOnboardingHTML, trimMarkdown } from './parser/parser.svelte'
import { rcbsChatParser } from '@panpka/rapidcbs'
vi.mock('@panpka/rapidcbs', { spy: true })
import { loadRapidCBS } from './parser/rapidcbs'

vi.hoisted(() => {
  window.matchMedia ??= ((query: string) => ({ matches: false, media: query })) as any
})

const state = vi.hoisted(() => ({
  db: {} as any,
}))

vi.mock(
  import('./storage/database.svelte'),
  () =>
    ({
      defaultSdDataFunc: () => ({}),
      newChatModelDefaults: () => ({}),
      appVer: '2026.12.1',
      getCurrentCharacter: () => state.db.characters?.[0],
      getCurrentChat: () => state.db.characters?.[0]?.chats?.[0],
      getDatabase: () => state.db,
    }) as typeof import('./storage/database.svelte'),
)

vi.mock('./alert', () => ({ notifySuccess: vi.fn(), alertStore: writable({}) }))

vi.mock(import('./globalApi.svelte'), () => ({
  aiWatermarkingLawApplies: () => false,
  getFileSrc: () => Promise.resolve(''),
}))

vi.mock(import('./stores.svelte'), () => ({
  DBState: {
    get db() {
      return state.db
    },
  },
  selIdState: { selId: 0 },
  selectedCharID: writable(0),
  moduleUpdate: writable(0),
  CurrentTriggerIdStore: writable(null),
}))

function createMockDb(useLegacyCBS = false) {
  return {
    username: 'Alice',
    useLegacyCBS,
    globalChatVariables: {},
    templateDefaultVariables: '',
    characters: [
      {
        type: 'character',
        chaId: 'char-1',
        name: 'Bob',
        defaultVariables: 'class=warrior',
        emotionImages: [],
        additionalAssets: [],
        chatPage: 0,
        chats: [
          {
            id: 'chat-1',
            fmIndex: -1,
            scriptstate: {
              '$class': 'warrior',
            } as Record<string, string>,
            message: [],
          },
        ],
      },
    ],
  }
}

vi.mock('@panpka/rapidcbs/rcbs.wasm?url', () => ({
  default: readFileSync('node_modules/@panpka/rapidcbs/dist/rcbs.wasm'),
}))
beforeAll(loadRapidCBS)

beforeEach(() => {
  vi.mocked(rcbsChatParser).mockClear()
  state.db = createMockDb(false)
})

describe('onboarding schema & helpers', () => {
  test('createOnboarding preserves existing fields and initializes new optional fields', () => {
    const ob = createOnboarding()
    expect(ob.enabled).toBe(true)
    expect(ob.mode).toBe('form')
    expect(ob.questions).toEqual([])
    expect(ob.html).toBe('')
    expect(ob.fullCustomHTML).toBe(false)
    expect(ob.floatingButton).toBe(false)
    expect(ob.floatingButtonHTML).toBe('')
  })

  test('normalizeOnboarding stays backwards-compatible with older cards and preserves new fields', () => {
    const legacy = normalizeOnboarding({
      enabled: true,
      mode: 'html',
      title: 'Intro',
      html: '<div>Hi</div>',
      floatingButton: true,
    })
    expect(legacy).toBeDefined()
    expect(legacy?.fullCustomHTML).toBe(false)
    expect(legacy?.floatingButtonHTML).toBe('')
    expect(legacy?.floatingButton).toBe(true)

    const expanded = normalizeOnboarding({
      enabled: true,
      mode: 'html',
      html: '<div>Custom</div>',
      fullCustomHTML: true,
      floatingButton: true,
      floatingButtonHTML: '<button>Open</button>',
    })
    expect(expanded?.fullCustomHTML).toBe(true)
    expect(expanded?.floatingButtonHTML).toBe('<button>Open</button>')
  })

  test('toggleMultipleValue toggles values in a JSON array string', () => {
    let cur = toggleMultipleValue(undefined, 'a')
    expect(JSON.parse(cur)).toEqual(['a'])
    cur = toggleMultipleValue(cur, 'b')
    expect(JSON.parse(cur)).toEqual(['a', 'b'])
    cur = toggleMultipleValue(cur, 'a')
    expect(JSON.parse(cur)).toEqual(['b'])
  })
})

describe('parseOnboardingHTML live updates & sanitization', () => {
  const template = `
    <div class="box">
      <button ${onboardingVarNameAttr}="class" ${onboardingVarValueAttr}="mage">Mage</button>
      <button ${onboardingVarNameAttr}="tags" ${onboardingVarValueAttr}="magic" ${onboardingVarModeAttr}="toggle">Magic</button>
      <button ${onboardingActionAttr}="done" onclick="alert(1)">Finish</button>
      <script>window.pwned = true</script>
      <span>Current: {{getvar::class}}</span>
      {{#when::class::vis::mage}}<p>Mage branch</p>{{:else}}<p>Other branch</p>{{/when}}
    </div>
  `

  test('re-renders live CBS after direct setChatVar updates in RapidCBS and sanitizes XSS', async () => {
    const char = state.db.characters[0]
    const initial = await parseOnboardingHTML(template, char)
    expect(initial).toContain('Current: warrior')
    expect(initial).toContain('Other branch')
    expect(initial).not.toContain('Mage branch')

    setChatVar('class', 'mage')
    const updated = await parseOnboardingHTML(template, char)
    expect(updated).toContain('Current: mage')
    expect(updated).toContain('Mage branch')
    expect(updated).not.toContain('Other branch')

    expect(rcbsChatParser).toHaveReturnedTimes(2)

    // Preserves onboarding attributes while stripping XSS vectors
    expect(updated).toContain(`${onboardingVarModeAttr}="toggle"`)
    expect(updated).toContain(`${onboardingActionAttr}="done"`)
    expect(updated).not.toContain('<script>')
    expect(updated).not.toContain('onclick=')
  })

  test('re-renders live CBS identically in legacy JS parser', async () => {
    state.db = createMockDb(true)
    const char = state.db.characters[0]
    setChatVar('class', 'mage')
    const updated = await parseOnboardingHTML(template, char)
    expect(updated).toContain('Current: mage')
    expect(updated).toContain('Mage branch')
    expect(rcbsChatParser).not.toHaveBeenCalled()
  })
})

describe('normalizeOnboarding', () => {
    test('returns undefined when a card has no onboarding', () => {
        expect(normalizeOnboarding(undefined)).toBeUndefined()
        expect(normalizeOnboarding('form')).toBeUndefined()
    })

    test('keeps a well-formed onboarding as is', () => {
        const onboarding = {
            enabled: true,
            mode: 'form',
            title: 'Start',
            description: 'Pick one',
            html: '',
            fullCustomHTML: true,
            floatingButton: true,
            floatingButtonHTML: '<button>Open</button>',
            questions: [{
                id: 'q1',
                title: 'Class',
                description: '',
                type: 'multiple',
                varName: 'class',
                required: true,
                placeholder: '',
                options: [{ label: 'Hunter', value: 'hunter' }],
            }],
        }
        expect(normalizeOnboarding(onboarding)).toEqual(onboarding)
    })

    test('coerces malformed fields instead of dropping the onboarding', () => {
        const normalized = normalizeOnboarding({
            enabled: 'yes',
            mode: 'popup',
            title: 3,
            questions: [null, { type: 'slider', options: [null, { label: 'A' }] }],
        })
        expect(normalized).toMatchObject({
            enabled: false,
            mode: 'form',
            title: '',
            floatingButton: false,
        })
        expect(normalized!.questions).toHaveLength(1)
        expect(normalized!.questions[0]).toMatchObject({
            type: 'single',
            varName: '',
            required: false,
            options: [{ label: 'A', value: '' }],
        })
        expect(normalized!.questions[0].id).not.toBe('')
    })
})

test('V3 card import and re-export retain custom layouts and buttons without embedding chat answers', async () => {
  const { importCharacterProcess, createBaseV3 } = await import('./characterCards')
  const onboarding = {
    ...createOnboarding(), mode: 'html', html: '<div>{{getvar::role}}</div>',
    fullCustomHTML: true, floatingButton: true, floatingButtonHTML: '<b>Open</b>',
  }
  const card = { spec: 'chara_card_v3', spec_version: '3.0', data: { name: 'Test', extensions: { risuai: { onboarding } } } }
  const index = await importCharacterProcess({ name: 'test.json', data: Buffer.from(JSON.stringify(card)) })
  const char = state.db.characters[index]
  expect(char.onboarding).toEqual(onboarding)
  applyOnboardingAnswers(char.chats[0], { role: 'mage' })
  const exported = createBaseV3(char)
  expect(exported.data.extensions.risuai.onboarding).toEqual(onboarding)
  expect(JSON.stringify(exported)).not.toContain('mage')
})

test('only a loaded unfinished chat gets a banner and completion never writes to a different chat', () => {
  const char = state.db.characters[0]
  const active = char.chats[0]
  char.onboarding = createOnboarding()
  expect(getActiveOnboarding(char)).toBeNull()
  char.onboarding.questions.push({ ...createOnboardingQuestion(), varName: 'class' })
  const other = { ...active, id: 'other', _placeholder: true, scriptstate: {} }
  expect(isOnboardingPending(char, other)).toBe(false)
  applyOnboardingAnswers(other, { class: 'mage' })
  expect(other.scriptstate).toEqual({})
  other._placeholder = false
  expect(isOnboardingPending(char, other)).toBe(true)
  applyOnboardingAnswers(other, { class: 'mage', '': 'ignored' })
  expect(other.scriptstate).toEqual({ $class: 'mage' })
  expect(isOnboardingPending(char, other)).toBe(false)
  expect(isOnboardingPending(char, active)).toBe(true)
  expect(active.scriptstate.$class).toBe('warrior')
  expect(getActiveOnboarding(char)).toBe(char.onboarding)
  char.onboarding.enabled = false
  expect(getActiveOnboarding(char)).toBeNull()
})

test('form defaults, required fields and multiple selections use CBS values', () => {
  const q = { ...createOnboardingQuestion(), required: true, varName: 'class' }
  expect(readFormAnswers([q])).toEqual({ class: 'warrior' })
  expect(getOptionValue({ label: 'Mage', value: '' })).toBe('Mage')
  expect(isQuestionAnswered({ ...q, type: 'text' }, { class: '  ' })).toBe(false)
  const multi = { ...q, type: 'multiple' as const }
  expect(isQuestionAnswered(multi, { class: '[]' })).toBe(false)
  expect(isQuestionAnswered(multi, { class: '["a"]' })).toBe(true)
  expect(parseMultipleValue('legacy')).toEqual(['legacy'])
  expect(isQuestionAnswered({ ...q, varName: 'constructor' }, {})).toBe(false)
})

test('onboarding attributes never leak into the message cache in either render order', async () => {
  for (const first of [true, false]) {
    const html = '<button risu-onboarding-action="done" risu-change-var-name="x">' + first + '</button>'
    if (first) expect(trimMarkdown(html)).not.toContain('risu-change-var-name')
    const rendered = await parseOnboardingHTML(html, state.db.characters[0])
    expect(rendered).toContain('risu-onboarding-action')
    expect(rendered).toContain('risu-change-var-name')
    expect(trimMarkdown(html)).not.toContain('risu-onboarding-action')
    expect(trimMarkdown(html)).not.toContain('risu-change-var-name')
  }
})

test('scoped HTML retains inlay placeholders and strips inline events', async () => {
  const html = '<style>.hero { color: red }</style><button class="hero" risu-onboarding-action="skip" onclick="bad()">Skip</button>{{inlay::image-123}}'
  const rendered = await parseOnboardingHTML(html, state.db.characters[0])
  expect(rendered).toContain('x-risu-hero')
  expect(rendered).toContain('risu-onboarding-action="skip"')
  expect(rendered).toContain('data-inlay-id="image-123"')
  expect(rendered).not.toContain('onclick')
})
