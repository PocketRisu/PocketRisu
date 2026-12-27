import { describe, expect, it, vi } from 'vitest'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const {
  COLD_STORAGE_HEADER,
  validTimestamp,
  latestMessageTime,
  isColdStorageChat,
  isColdStorageCharacter,
  collectColdStorageKeys,
  resolveChatActivity,
  computeCharacterRecentActivity,
  jsonUtf8Bytes,
  expandColdStorageCharacterReadOnly,
  expandColdStorageChatReadOnly,
  estimateChatUtf8Bytes,
  estimateCharacterCardUtf8Bytes,
  estimateCharacterChatsUtf8Bytes,
} = require('./characterActivity.cjs')

describe('characterActivity', () => {
  describe('validTimestamp', () => {
    it('returns finite positive numbers as-is', () => {
      expect(validTimestamp(1)).toBe(1)
      expect(validTimestamp(1_700_000_000_000)).toBe(1_700_000_000_000)
    })

    it('normalizes zero, negative, non-finite, and non-number inputs to 0', () => {
      expect(validTimestamp(0)).toBe(0)
      expect(validTimestamp(-100)).toBe(0)
      expect(validTimestamp(Number.NaN)).toBe(0)
      expect(validTimestamp(Number.POSITIVE_INFINITY)).toBe(0)
      expect(validTimestamp(Number.NEGATIVE_INFINITY)).toBe(0)
      expect(validTimestamp(null)).toBe(0)
      expect(validTimestamp(undefined)).toBe(0)
      expect(validTimestamp('1700000000000')).toBe(0)
      expect(validTimestamp({})).toBe(0)
    })
  })

  describe('latestMessageTime', () => {
    it('returns 0 for empty or non-array inputs', () => {
      expect(latestMessageTime([])).toBe(0)
      expect(latestMessageTime(null)).toBe(0)
      expect(latestMessageTime(undefined)).toBe(0)
      expect(latestMessageTime('not-an-array')).toBe(0)
    })

    it('scans every message including out-of-order and invalid timestamps', () => {
      const messages = [
        { role: 'user', data: 'm1', time: 5_000 },
        { role: 'char', data: 'm2', time: 9_500 },
        { role: 'user', data: 'm3', time: 2_000 },
        { role: 'char', data: 'm4' },
        { role: 'user', data: 'm5', time: Number.NaN },
        { role: 'char', data: 'm6', time: -100 },
        { role: 'user', data: 'm7', time: '99999' },
        null,
      ]
      expect(latestMessageTime(messages)).toBe(9_500)
    })
  })

  describe('resolveChatActivity', () => {
    it('returns CHAT_MISSING when fullChat is absent or bodiless', () => {
      expect(resolveChatActivity({ id: 'c1', _stub: true, lastDate: 1000 }, null, null)).toEqual({
        activity: null,
        unavailable: 'CHAT_MISSING',
      })
      expect(resolveChatActivity({ id: 'c1', _stub: true }, undefined, null)).toEqual({
        activity: null,
        unavailable: 'CHAT_MISSING',
      })
      expect(resolveChatActivity({ id: 'c1', _stub: true }, { id: 'c1', _stub: true }, null)).toEqual({
        activity: null,
        unavailable: 'CHAT_MISSING',
      })
      expect(resolveChatActivity({ id: 'c1', _stub: true }, { id: 'c1', lastDate: 5000 }, null)).toEqual({
        activity: null,
        unavailable: 'CHAT_MISSING',
      })
    })

    it('matches mergeChatStubWithFullChat `in` semantics for explicit null/undefined stub lastDate', () => {
      const fullChat = {
        id: 'c1',
        lastDate: 50_000,
        message: [{ role: 'user', data: 'hi', time: 20_000 }],
      }

      // Explicit null on stub clears fullChat.lastDate -> falls back to message time.
      expect(resolveChatActivity({ id: 'c1', _stub: true, lastDate: null }, fullChat, null)).toEqual({
        activity: 20_000,
      })

      // Explicit undefined key on stub also overrides fullChat.lastDate (`in` semantics).
      expect(resolveChatActivity({ id: 'c1', _stub: true, lastDate: undefined }, fullChat, null)).toEqual({
        activity: 20_000,
      })

      // Absent `lastDate` key on stub inherits fullChat.lastDate.
      expect(resolveChatActivity({ id: 'c1', _stub: true }, fullChat, null)).toEqual({
        activity: 50_000,
      })

      // Newer stub lastDate wins over both fullChat.lastDate and messages.
      expect(resolveChatActivity({ id: 'c1', _stub: true, lastDate: 80_000 }, fullChat, null)).toEqual({
        activity: 80_000,
      })
    })

    it('evaluates cold-storage chats read-only for array payload shape and ignores sentinel time', () => {
      const sentinelMsg = Object.freeze({
        role: 'char',
        data: `${COLD_STORAGE_HEADER}cold-key-arr`,
        time: 999_999_999,
      })
      const fullChat = Object.freeze({
        id: 'c-cold-arr',
        lastDate: 10_000,
        message: Object.freeze([sentinelMsg]),
      })
      expect(isColdStorageChat(fullChat)).toBe(true)

      const readColdEntry = vi.fn((key: string, opts?: { migrateLegacy?: boolean }) => {
        expect(key).toBe('cold-key-arr')
        expect(opts).toEqual({ migrateLegacy: false })
        return {
          coldData: [
            { role: 'user', data: 'old', time: 15_000 },
            { role: 'char', data: 'older', time: 12_000 },
          ],
        }
      })

      const res = resolveChatActivity({ id: 'c-cold-arr', _stub: true }, fullChat, readColdEntry)
      expect(res).toEqual({ activity: 15_000 })
      expect(readColdEntry).toHaveBeenCalledTimes(1)
      // Frozen input guarantees zero mutation of fullChat or its message array.
      expect(fullChat.message[0].data).toBe(`${COLD_STORAGE_HEADER}cold-key-arr`)
    })

    it('evaluates cold-storage chats read-only for { message } object payload shape', () => {
      const fullChat = Object.freeze({
        id: 'c-cold-obj',
        lastDate: 30_000,
        message: Object.freeze([{ role: 'char', data: `${COLD_STORAGE_HEADER}cold-key-obj`, time: 999_999 }]),
      })
      const readColdEntry = vi.fn(() => ({
        coldData: {
          message: [
            { role: 'user', data: 'a', time: 10_000 },
            { role: 'char', data: 'b', time: 42_000 },
          ],
          localLore: [],
        },
      }))

      expect(resolveChatActivity({ id: 'c-cold-obj', _stub: true }, fullChat, readColdEntry)).toEqual({
        activity: 42_000,
      })
      expect(readColdEntry).toHaveBeenCalledWith('cold-key-obj', { migrateLegacy: false })
    })

    it('returns COLD_STORAGE_UNAVAILABLE when cold entry is missing, malformed, or throws', () => {
      const fullChat = {
        id: 'c-cold-bad',
        lastDate: 10_000,
        message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}missing-key` }],
      }

      expect(resolveChatActivity(fullChat, fullChat, () => null)).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(resolveChatActivity(fullChat, fullChat, () => ({ coldData: {} }))).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(resolveChatActivity(fullChat, fullChat, () => ({ coldData: 'corrupt' }))).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(resolveChatActivity(fullChat, fullChat, () => { throw new Error('corrupt gzip') })).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(resolveChatActivity(fullChat, fullChat, null)).toEqual({
        activity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
    })
  })

  describe('computeCharacterRecentActivity', () => {
    it('returns 0 for a character with no chats and no timestamps', () => {
      expect(computeCharacterRecentActivity({ chaId: 'empty', chats: [] }, () => null, null)).toEqual({
        recentActivity: 0,
      })
      expect(computeCharacterRecentActivity({ chaId: 'no-ts', lastInteraction: 0, chats: [{ id: 'c1', message: [{ role: 'user', data: 'hi' }] }] }, (c) => c, null)).toEqual({
        recentActivity: 0,
      })
    })

    it('picks newer chat message timestamp when lastInteraction is stale', () => {
      const sixtyDaysAgo = 1_700_000_000_000
      const yesterday = sixtyDaysAgo + 59 * 86_400_000
      const character = {
        chaId: 'stale-interaction',
        lastInteraction: sixtyDaysAgo,
        chats: [
          { id: 'c1', _stub: true },
          { id: 'c2', _stub: true, lastDate: sixtyDaysAgo + 1000 },
        ],
      }
      const chatMap = new Map<string, any>([
        ['c1', { id: 'c1', message: [{ role: 'user', data: 'older', time: sixtyDaysAgo + 500 }] }],
        ['c2', { id: 'c2', message: [{ role: 'char', data: 'recent', time: yesterday }] }],
      ])

      const res = computeCharacterRecentActivity(character, (stub) => chatMap.get(stub.id), null)
      expect(res).toEqual({ recentActivity: yesterday })
    })

    it('fails closed if any listed chat is missing or cold storage is unavailable', () => {
      const character = {
        chaId: 'partial-loss',
        lastInteraction: 50_000,
        chats: [
          { id: 'ok', _stub: true },
          { id: 'gone', _stub: true },
        ],
      }
      const chatMap = new Map<string, any>([
        ['ok', { id: 'ok', message: [{ role: 'user', data: 'hi', time: 90_000 }] }],
      ])

      expect(computeCharacterRecentActivity(character, (stub) => chatMap.get(stub.id) ?? null, null)).toEqual({
        recentActivity: null,
        unavailable: 'CHAT_MISSING',
      })

      const coldChar = {
        chaId: 'cold-loss',
        lastInteraction: 50_000,
        chats: [
          { id: 'ok', message: [{ role: 'user', data: 'hi', time: 90_000 }] },
          { id: 'cold', message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}lost-key` }] },
        ],
      }
      expect(computeCharacterRecentActivity(coldChar, (c) => c, () => null)).toEqual({
        recentActivity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
    })

    it('fails closed with CHAT_MISSING on null, undefined, or non-object chat slots', () => {
      const withNull = {
        chaId: 'null-slot',
        lastInteraction: 50_000,
        chats: [null],
      }
      expect(computeCharacterRecentActivity(withNull, (c) => c, null)).toEqual({
        recentActivity: null,
        unavailable: 'CHAT_MISSING',
      })

      const withMixed = {
        chaId: 'mixed-slot',
        lastInteraction: 50_000,
        chats: [
          { id: 'ok', message: [{ role: 'user', data: 'hi', time: 90_000 }] },
          undefined,
        ],
      }
      expect(computeCharacterRecentActivity(withMixed, (c) => c, null)).toEqual({
        recentActivity: null,
        unavailable: 'CHAT_MISSING',
      })

      const withPrimitive = {
        chaId: 'primitive-slot',
        lastInteraction: 50_000,
        chats: ['corrupt-chat'],
      }
      expect(computeCharacterRecentActivity(withPrimitive, (c) => c, null)).toEqual({
        recentActivity: null,
        unavailable: 'CHAT_MISSING',
      })
    })
  })

  describe('collectColdStorageKeys', () => {
    it('extracts unique non-empty cold-storage sentinel keys in order and ignores non-sentinel chats', () => {
      const character = {
        chaId: 'cold-collector',
        chats: [
          { id: 'normal', message: [{ role: 'user', data: 'hello' }] },
          { id: 'cold-1', message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}key-alpha` }] },
          null,
          { id: 'cold-dup', message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}key-alpha` }] },
          { id: 'cold-empty', message: [{ role: 'char', data: COLD_STORAGE_HEADER }] },
          { id: 'cold-2', message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}key-beta` }] },
        ],
      }
      expect(collectColdStorageKeys(character)).toEqual(['key-alpha', 'key-beta'])
      expect(collectColdStorageKeys({ chaId: 'no-chats' })).toEqual([])
      expect(collectColdStorageKeys(null)).toEqual([])
    })
  })

  describe('UTF-8 size & read-only cold-storage estimation', () => {
    it('ranks 264,000 UTF-8 bytes of Korean above 240,000 UTF-8 bytes of English', () => {
      // 88,000 Korean syllables = 264,000 UTF-8 bytes (UTF-16 .length = 88,000).
      // 240,000 ASCII chars    = 240,000 UTF-8 bytes (UTF-16 .length = 240,000).
      const koreanChat = {
        id: 'ko-chat',
        name: 'Korean',
        message: [{ role: 'user', data: '가'.repeat(88_000) }],
      }
      const englishChat = {
        id: 'en-chat',
        name: 'English',
        message: [{ role: 'user', data: 'a'.repeat(240_000) }],
      }

      const koBytes = jsonUtf8Bytes(koreanChat)
      const enBytes = jsonUtf8Bytes(englishChat)
      expect(koBytes).toBeGreaterThan(264_000)
      expect(enBytes).toBeGreaterThan(240_000)
      expect(koBytes!).toBeGreaterThan(enBytes!)
    })

    it('expands cold-storage chat read-only and matches restored chat UTF-8 byte count identically', () => {
      const COLD_KEY = 'cold-size-uuid'
      const coldPayload = {
        message: [
          { role: 'user', data: '한글 메시지 테스트 '.repeat(500), time: 1_700_000_000_000 },
          { role: 'char', data: 'Reply with emoji 😀 and text '.repeat(500), time: 1_700_000_005_000 },
        ],
        hypaV3Data: { summaries: [{ text: '요약', chatMemos: ['m1'] }] },
        scriptstate: { flag: '1' },
        localLore: [{ key: 'lore', content: '내용' }],
      }
      const coldChat = {
        id: 'c-cold',
        name: 'Cold Chat',
        lastDate: 1_700_000_000_000,
        note: 'n',
        localLore: [],
        message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${COLD_KEY}` }],
      }
      const restoredChat = {
        ...coldChat,
        lastDate: 1_700_000_005_000,
        message: coldPayload.message,
        hypaV3Data: coldPayload.hypaV3Data,
        scriptstate: coldPayload.scriptstate,
        localLore: coldPayload.localLore,
      }

      const calls: Array<{ key: string; options: any }> = []
      const reader = (key: string, options?: any) => {
        calls.push({ key, options })
        return { coldData: coldPayload }
      }

      const expanded = expandColdStorageChatReadOnly(coldChat, reader)
      expect(expanded).toEqual(restoredChat)
      // Must remain strictly read-only and pass migrateLegacy: false.
      expect(coldChat.message).toEqual([{ role: 'char', data: `${COLD_STORAGE_HEADER}${COLD_KEY}` }])
      expect(calls).toEqual([{ key: COLD_KEY, options: { migrateLegacy: false } }])

      const coldEst = estimateChatUtf8Bytes(coldChat, reader)
      const restoredEst = estimateChatUtf8Bytes(restoredChat, reader)
      expect(coldEst).toEqual(restoredEst)
      expect(coldEst.bytes).toBe(Buffer.byteLength(JSON.stringify(restoredChat), 'utf-8'))
    })

    it('fails closed on missing/corrupt cold storage or missing/stub chats', () => {
      const coldChat = {
        id: 'c-cold-broken',
        message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}missing-key` }],
      }
      expect(estimateChatUtf8Bytes(coldChat, () => null)).toEqual({
        bytes: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(estimateChatUtf8Bytes(coldChat, () => { throw new Error('corrupt') })).toEqual({
        bytes: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(estimateChatUtf8Bytes(coldChat, () => ({ coldData: { message: 'not-array' } }))).toEqual({
        bytes: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(estimateChatUtf8Bytes({ id: 'stub', _stub: true }, null)).toEqual({
        bytes: null,
        unavailable: 'CHAT_MISSING',
      })
      expect(estimateChatUtf8Bytes(null, null)).toEqual({
        bytes: null,
        unavailable: 'CHAT_MISSING',
      })

      const char = {
        chaId: 'c1',
        name: '테스트',
        chats: [
          { id: 'ok', message: [{ role: 'user', data: 'hi' }] },
          coldChat,
        ],
      }
      expect(estimateCharacterChatsUtf8Bytes(char, (c) => c, () => null)).toEqual({
        bytes: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      })
      expect(estimateCharacterCardUtf8Bytes(char, 128)).toBe(
        Buffer.byteLength(JSON.stringify({ chaId: 'c1', name: '테스트' }), 'utf-8') + 128,
      )
    })

    it('produces byte-identical card estimates for stripped additionalAssetManifest active cards and hydrated archived cards while ignoring trashTime', () => {
      const manifestItems = [
        ['bg-main', 'assets/bg-main.png', 'png'],
        ['한글-에셋', 'assets/ko-asset.webp', 'webp'],
      ]
      const activeStrippedCard = {
        chaId: 'c-manifest-parity',
        name: '캐릭터',
        desc: '설명 본문',
        additionalAssetManifest: { id: 'manifest-1', count: 2, bytes: 999 },
        trashTime: 1_700_000_000_000,
        chats: [{ id: 'ch1', _stub: true }],
      }
      const archivedHydratedCard = {
        chaId: 'c-manifest-parity',
        name: '캐릭터',
        desc: '설명 본문',
        additionalAssets: manifestItems,
        chats: [{ id: 'ch1', message: [{ role: 'user', data: 'hi' }] }],
      }

      const activeBytes = estimateCharacterCardUtf8Bytes(activeStrippedCard, { manifestItems })
      const archivedBytes = estimateCharacterCardUtf8Bytes(archivedHydratedCard)
      expect(activeBytes).toBe(archivedBytes)
      expect(activeBytes).toBe(
        Buffer.byteLength(JSON.stringify({
          chaId: 'c-manifest-parity',
          name: '캐릭터',
          desc: '설명 본문',
          additionalAssets: manifestItems,
        }), 'utf-8'),
      )
    })

    it('matches restoreColdStorageChat lastDate rules across undated, legacy array, object, negative/zero, and newer stub timestamps', () => {
      const legacyArrayChat = Object.freeze({
        id: 'c-arr-nodate',
        name: 'Legacy Array',
        message: Object.freeze([{ role: 'char', data: `${COLD_STORAGE_HEADER}arr-nodate`, time: 9_999_999 }]),
      })
      const expandedArr = expandColdStorageChatReadOnly(legacyArrayChat, () => ({
        coldData: [
          { role: 'user', data: 'a', time: 20_000 },
          { role: 'char', data: 'b', time: 55_000 },
        ],
      }))
      expect(expandedArr?.lastDate).toBe(55_000)
      expect('lastDate' in legacyArrayChat).toBe(false)

      const objNoDateChat = Object.freeze({
        id: 'c-obj-nodate',
        name: 'Object NoDate',
        message: Object.freeze([{ role: 'char', data: `${COLD_STORAGE_HEADER}obj-nodate` }]),
      })
      const expandedObj = expandColdStorageChatReadOnly(objNoDateChat, () => ({
        coldData: {
          message: [{ role: 'user', data: 'hello', time: 77_000 }],
          scriptstate: { k: 'v' },
        },
      }))
      expect(expandedObj?.lastDate).toBe(77_000)
      expect(expandedObj?.scriptstate).toEqual({ k: 'v' })

      // Undated cold chat keeps lastDate absent.
      const undatedChat = {
        id: 'c-undated',
        message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}undated`, time: 9_999_999 }],
      }
      const expandedUndated = expandColdStorageChatReadOnly(undatedChat, () => ({
        coldData: { message: [{ role: 'user', data: 'no time here' }] },
      }))
      expect('lastDate' in expandedUndated!).toBe(false)

      // Zero or negative lastDate stays untouched when messages are undated, and is replaced by positive msg.time.
      const negChatUndated = {
        id: 'c-neg-undated',
        lastDate: -50,
        message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}neg-undated` }],
      }
      expect(expandColdStorageChatReadOnly(negChatUndated, () => ({
        coldData: [{ role: 'user', data: 'x' }],
      }))?.lastDate).toBe(-50)

      const zeroChatDated = {
        id: 'c-zero-dated',
        lastDate: 0,
        message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}zero-dated` }],
      }
      expect(expandColdStorageChatReadOnly(zeroChatDated, () => ({
        coldData: [{ role: 'user', data: 'x', time: 42_000 }],
      }))?.lastDate).toBe(42_000)

      // Existing newer lastDate wins over older message timestamps.
      const newerStubChat = {
        id: 'c-newer',
        lastDate: 90_000,
        message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}newer` }],
      }
      expect(expandColdStorageChatReadOnly(newerStubChat, () => ({
        coldData: [{ role: 'user', data: 'x', time: 40_000 }],
      }))?.lastDate).toBe(90_000)
    })
  })

  describe('expandColdStorageCharacterReadOnly', () => {
    const oldTs = 1_700_000_000_000
    const recentTs = oldTs + 4 * 86_400_000

    it('expands legacy and modern cold character stubs read-only with restoreColdStorageCharacter semantics', () => {
      const calls: Array<{ key: string; options: any }> = []
      const body = {
        chaId: 'cold-char-1',
        name: 'Cold Character',
        desc: 'Full body description',
        lastInteraction: oldTs,
        trashTime: oldTs,
        chats: [{ message: [{ role: 'user', data: 'kept', time: oldTs }] }],
      }
      const reader = (key: string, options?: any) => {
        calls.push({ key, options })
        return { coldData: { character: body } }
      }

      // 1. Legacy stub omitting both lastInteraction and trashTime inherits body trash/activity state.
      const legacyStub = Object.freeze({
        chaId: 'cold-char-1',
        name: 'Stub',
        coldstorage: 'key-1',
        coldStoragedChats: ['c1'],
        chats: Object.freeze([{ message: [{ role: 'char', data: '', time: Date.now() }] }]),
      })
      expect(isColdStorageCharacter(legacyStub)).toBe(true)
      const expandedLegacy = expandColdStorageCharacterReadOnly(legacyStub, reader)
      expect(expandedLegacy).not.toBeNull()
      expect(expandedLegacy!.desc).toBe('Full body description')
      expect(expandedLegacy!.lastInteraction).toBe(oldTs)
      expect(expandedLegacy!.trashTime).toBe(oldTs)
      expect('coldstorage' in expandedLegacy!).toBe(false)
      expect('coldStoragedChats' in expandedLegacy!).toBe(false)
      expect(calls).toEqual([{ key: 'key-1', options: { migrateLegacy: false } }])

      // 2. Modern stub with lastInteraction and omitted trashTime keeps stub lastInteraction and clears body trashTime.
      const restoredStub = {
        chaId: 'cold-char-1',
        name: 'Stub',
        coldstorage: 'key-1',
        lastInteraction: recentTs,
        chats: [],
      }
      const expandedRestored = expandColdStorageCharacterReadOnly(restoredStub, reader)
      expect(expandedRestored!.lastInteraction).toBe(recentTs)
      expect('trashTime' in expandedRestored!).toBe(false)

      // 3. Modern stub with explicit trashTime preserves both timestamps.
      const redeletedStub = {
        chaId: 'cold-char-1',
        name: 'Stub',
        coldstorage: 'key-1',
        lastInteraction: oldTs,
        trashTime: recentTs,
        chats: [],
      }
      const expandedRedel = expandColdStorageCharacterReadOnly(redeletedStub, reader)
      expect(expandedRedel!.lastInteraction).toBe(oldTs)
      expect(expandedRedel!.trashTime).toBe(recentTs)

      // 4. Explicit null trashTime clears body trashTime.
      const explicitClearStub = {
        chaId: 'cold-char-1',
        name: 'Stub',
        coldstorage: 'key-1',
        trashTime: null,
        chats: [],
      }
      const expandedCleared = expandColdStorageCharacterReadOnly(explicitClearStub, reader)
      expect(expandedCleared!.lastInteraction).toBe(oldTs)
      expect('trashTime' in expandedCleared!).toBe(false)
    })

    it('fails closed on missing, corrupt, invalid-shape, or chaId-mismatched cold character entries', () => {
      const stub = { chaId: 'cold-char-x', name: 'Stub', coldstorage: 'k-x', chats: [] }
      expect(isColdStorageCharacter({ chaId: 'plain' })).toBe(false)
      expect(expandColdStorageCharacterReadOnly(stub, () => null)).toBeNull()
      expect(expandColdStorageCharacterReadOnly(stub, () => { throw new Error('corrupt') })).toBeNull()
      expect(expandColdStorageCharacterReadOnly(stub, () => ({ coldData: null }))).toBeNull()
      expect(expandColdStorageCharacterReadOnly(stub, () => ({ coldData: { character: [] } }))).toBeNull()
      expect(expandColdStorageCharacterReadOnly(stub, () => ({ coldData: { character: 'bad' } }))).toBeNull()
      expect(expandColdStorageCharacterReadOnly(stub, () => ({
        coldData: { character: { chaId: 'different-id', name: 'Impostor', chats: [] } },
      }))).toBeNull()
      expect(expandColdStorageCharacterReadOnly({ chaId: 'cold-char-x', coldstorage: 123 as any }, () => ({
        coldData: { character: { chaId: 'cold-char-x', chats: [] } },
      }))).toBeNull()
      expect(expandColdStorageCharacterReadOnly(stub, null)).toBeNull()
    })
  })
})
